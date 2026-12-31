//! Linux (WebKitGTK) platform workarounds.
//!
//! Two WebKitGTK behaviours break Messenger in E2EE (1:1) chats, which render
//! inside the cross-origin `www.fbsbx.com/maw_proxy_page` iframe. Group chats
//! render in the main frame and are unaffected.
//!
//! 1. **Third-party cookies are blocked by default.** WebKitGTK's default
//!    cookie policy maps to `WebKitCookieAcceptPolicy::NoThirdParty`
//!    (`ExclusivelyFromMainDocumentDomain`). Messenger's encrypted GIF picker
//!    explicitly requires third-party cookies (browsers show
//!    "To Enable GIFs, please consent to 3rd party cookies in your privacy
//!    settings"), so on WebKitGTK it loads no GIFs/offers in DMs. Allow cookies
//!    for this app's WebView data store; DISABLE ITP too so ITP cannot block
//!    them on its own.
//! 2. **File chooser hides files with an unknown `accept` MIME type.** WebKitGTK
//!    builds its GTK file filter from the MIME types of the HTML `accept`
//!    attribute only (extensions are dropped when unknown) and installs it as
//!    the dialog's only filter. If none of those MIME types are known to the
//!    host's shared-mime-info, the dialog shows only folders and offers no
//!    "All files" fallback. Replace WebKitGTK's chooser via the
//!    `run-file-chooser` signal with our own `GtkFileChooserNative` that always
//!    has an `*` (all files) filter; when a requested MIME type is unknown we
//!    select the all-files filter first so files are never hidden by default.

use std::collections::HashSet;

/// One GTK file-chooser filter built from a page's `<input accept>` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileFilterSpec {
    pub(crate) name: String,
    pub(crate) mime_types: Vec<String>,
    pub(crate) patterns: Vec<String>,
}

pub(crate) const ALL_FILES_FILTER_NAME: &str = "All files";
pub(crate) const SUPPORTED_FILES_FILTER_NAME: &str = "Supported files";

/// Normalizes the MIME type list WebKitGTK exposes for an `accept` attribute.
///
/// Trims/lowercases, drops empties, deduplicates, and treats `*/*` (or `*`)
/// as "no filter" by yielding an empty vec — callers then keep WebKitGTK's
/// default chooser, which shows every file.
pub(crate) fn normalize_mime_types(mime_types: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in mime_types {
        let mime = raw.trim().to_ascii_lowercase();
        if mime.is_empty() {
            continue;
        }
        if mime == "*/*" || mime == "*" {
            return Vec::new();
        }
        if !out.contains(&mime) {
            out.push(mime);
        }
    }
    out
}

/// Builds the filter list for a page-supplied `accept` MIME list.
///
/// Returns an empty vec when [`normalize_mime_types`] found no meaningful
/// filter. Otherwise always returns a "Supported files" filter plus an
/// "All files" (`*`) filter. `all_requested_known == false` puts "All files"
/// first so an unknown MIME type can never leave the user staring at an
/// empty folder list.
pub(crate) fn build_file_filters(
    mime_types: &[String],
    all_requested_known: bool,
) -> Vec<FileFilterSpec> {
    let normalized = normalize_mime_types(mime_types);
    if normalized.is_empty() {
        return Vec::new();
    }

    let supported = FileFilterSpec {
        name: SUPPORTED_FILES_FILTER_NAME.to_string(),
        mime_types: normalized,
        patterns: Vec::new(),
    };
    let all_files = FileFilterSpec {
        name: ALL_FILES_FILTER_NAME.to_string(),
        mime_types: Vec::new(),
        patterns: vec!["*".to_string()],
    };

    if all_requested_known {
        vec![supported, all_files]
    } else {
        vec![all_files, supported]
    }
}

/// Returns `true` when a normalized MIME type is registered in the supplied
/// host MIME database (or is a `major/*` wildcard whose major type exists).
///
/// On Unix `g_content_type_from_mime_type()` returns a string even for
/// unregistered MIME types, so callers must check against the registered type
/// list (`g_content_types_get_registered()` on Linux) rather than testing
/// `g_content_type_from_mime_type().is_some()`.
pub(crate) fn is_mime_type_known(mime: &str, registered_types: &HashSet<String>) -> bool {
    let mime = mime.trim().to_ascii_lowercase();
    if let Some(major) = mime.strip_suffix("/*") {
        if major.is_empty() {
            return false;
        }
        let prefix = format!("{major}/");
        return registered_types
            .iter()
            .any(|known| known.starts_with(&prefix));
    }
    registered_types.contains(&mime)
}

/// Classifies all non-wildcard-all MIME types from an `accept` list against
/// the host MIME database. Returns `true` for an empty / `*/*` list (no
/// filtering requested).
pub(crate) fn all_requested_mime_types_known(
    mime_types: &[String],
    registered_types: &HashSet<String>,
) -> bool {
    let normalized = normalize_mime_types(mime_types);
    normalized
        .iter()
        .all(|mime| is_mime_type_known(mime, registered_types))
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{all_requested_mime_types_known, build_file_filters};
    use gtk::prelude::*;
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::rc::Rc;
    use webkit2gtk::glib::translate::ToGlibPtr;
    use webkit2gtk::{
        CookieAcceptPolicy, CookieManagerExt, FileChooserRequestExt, WebView, WebViewExt,
        WebsiteDataManagerExt,
    };

    /// Applies the Linux WebKitGTK fixes to a webview.
    ///
    /// Must be called once on the main window; its `WebsiteDataManager` (cookie
    /// policy) is shared by the app's WebKitGTK web context.
    pub(crate) fn configure_webview(window: &tauri::WebviewWindow) {
        if let Err(e) = window.with_webview(|platform_webview| {
            let view = platform_webview.inner();

            if let Some(data_manager) = view.website_data_manager() {
                let itp_was_enabled = data_manager.is_itp_enabled();
                data_manager.set_itp_enabled(false);
                if let Some(cookie_manager) = data_manager.cookie_manager() {
                    cookie_manager.set_accept_policy(CookieAcceptPolicy::Always);
                    log::info!(
                        "[MessengerX][Linux] enabled third-party cookies \
                         (cookie_policy=Always, itp_was_enabled={itp_was_enabled}); \
                         needed by Messenger E2EE iframe GIF picker"
                    );
                } else {
                    log::warn!(
                        "[MessengerX][Linux] WebKitGTK data manager has no cookie manager; \
                         E2EE GIF picker may stay broken"
                    );
                }
            } else {
                log::warn!(
                    "[MessengerX][Linux] WebKitGTK view has no data manager; \
                     E2EE GIF picker may stay broken"
                );
            }

            install_file_chooser(&view);
        }) {
            log::warn!("[MessengerX][Linux] Failed to apply WebKitGTK platform fixes: {e}");
        }
    }

    /// Returns the host's registered MIME types (shared-mime-info on Linux).
    ///
    /// `g_content_type_from_mime_type()` cannot be used for membership because
    /// on Unix it always returns a string (the unaliased input, even when the
    /// type is not registered). `g_content_types_get_registered()` enumerates
    /// the installed MIME definitions instead.
    fn registered_content_types() -> HashSet<String> {
        gtk::gio::content_types_get_registered()
            .iter()
            .map(|content_type| content_type.to_ascii_lowercase())
            .collect()
    }

    /// Canonicalizes a MIME type through GLib alias resolution so aliases like
    /// `image/jpg` match their registered canonical type `image/jpeg`.
    fn canonical_mime_type(mime: &str) -> String {
        let trimmed = mime.trim().to_ascii_lowercase();
        if trimmed.contains('*') {
            return trimmed;
        }
        gtk::gio::content_type_from_mime_type(&trimmed)
            .map(|canonical| canonical.to_string().to_ascii_lowercase())
            .unwrap_or(trimmed)
    }

    /// Replaces WebKitGTK's file chooser with one that always offers an
    /// "All files" filter, so an `accept` filter with unknown MIME types cannot
    /// hide every file (leaving only folders visible).
    fn install_file_chooser(view: &WebView) {
        let _ = view.connect_run_file_chooser(|view, request| {
            let mime_types: Vec<String> = request
                .mime_types()
                .iter()
                .map(|mime| mime.to_string())
                .collect();
            let canonical_mime_types: Vec<String> = mime_types
                .iter()
                .map(|mime| canonical_mime_type(mime))
                .collect();
            let registered_types = registered_content_types();
            let all_requested_known =
                all_requested_mime_types_known(&canonical_mime_types, &registered_types);
            let filters = build_file_filters(&mime_types, all_requested_known);

            // No meaningful accept filter (empty / */*): keep WebKitGTK's
            // default chooser, which already shows every file.
            if filters.is_empty() {
                return false;
            }

            let multiple = request.selects_multiple();
            log::info!(
                "[MessengerX][FileChooser] replacing WebKitGTK chooser: \
                 mime_types={mime_types:?} multiple={multiple} default_filter={:?}",
                filters[0].name
            );

            let parent = view
                .toplevel()
                .and_then(|widget| widget.downcast::<gtk::Window>().ok());
            let dialog = gtk::FileChooserNative::new(
                Some(if multiple {
                    "Select Files"
                } else {
                    "Select File"
                }),
                parent.as_ref(),
                gtk::FileChooserAction::Open,
                None,
                None,
            );
            dialog.set_modal(true);
            dialog.set_select_multiple(multiple);

            for (index, spec) in filters.iter().enumerate() {
                let filter = gtk::FileFilter::new();
                filter.set_name(Some(&spec.name));
                for mime in &spec.mime_types {
                    filter.add_mime_type(mime);
                }
                for pattern in &spec.patterns {
                    filter.add_pattern(pattern);
                }
                dialog.add_filter(filter.clone());
                if index == 0 {
                    dialog.set_filter(&filter);
                }
            }

            if !multiple {
                if let Some(file) = request.selected_files().first() {
                    let _ = dialog.set_filename(file.as_str());
                }
            }

            // Keep the native dialog alive until its response arrives, as
            // WebKitGTK's own chooser implementation does.
            let held = Rc::new(RefCell::new(Some(dialog.clone())));
            let request = request.clone();
            dialog.connect_response(move |dialog, response| {
                let paths: Vec<std::path::PathBuf> = if response == gtk::ResponseType::Accept {
                    dialog.filenames()
                } else {
                    Vec::new()
                };

                if paths.is_empty() {
                    request.cancel();
                } else {
                    // Linux paths are arbitrary bytes, not necessarily UTF-8.
                    // The safe `select_files(&[&str])` wrapper would require
                    // UTF-8 and drop/garbled non-UTF-8 filenames; pass native
                    // filename bytes to WebKit's C API exactly like
                    // WebKitGTK's own file chooser does (g_file_get_path()).
                    let native_paths: Vec<CString> = paths
                        .iter()
                        .map(|path| CString::new(path.as_os_str().as_bytes()))
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap_or_default();
                    if native_paths.is_empty() {
                        request.cancel();
                    } else {
                        let mut ptrs: Vec<*const std::ffi::c_char> =
                            native_paths.iter().map(|path| path.as_ptr()).collect();
                        ptrs.push(std::ptr::null());
                        let raw_request = ToGlibPtr::<
                                *mut webkit2gtk::ffi::WebKitFileChooserRequest,
                            >::to_glib_none(&request)
                            .0;
                        unsafe {
                            webkit2gtk::ffi::webkit_file_chooser_request_select_files(
                                raw_request,
                                ptrs.as_ptr(),
                            );
                        }
                    }
                }

                dialog.destroy();
                held.borrow_mut().take();
            });
            dialog.show();
            true
        });
    }
}

#[cfg(target_os = "linux")]
pub(crate) use platform::configure_webview;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn mimes(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn registered(values: &[&str]) -> HashSet<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn no_filter_or_wildcard_all_keeps_default_chooser() {
        assert!(build_file_filters(&[], true).is_empty());
        assert!(build_file_filters(&mimes(&["*/*"]), true).is_empty());
        assert!(build_file_filters(&mimes(&["*"]), true).is_empty());
        assert!(build_file_filters(&mimes(&["image/*", "*/*"]), true).is_empty());
        assert!(build_file_filters(&mimes(&["  ", ""]), true).is_empty());
    }

    #[test]
    fn normalizes_trims_lowercases_and_deduplicates_mime_types() {
        let normalized =
            normalize_mime_types(&mimes(&[" IMAGE/JPEG ", "image/jpeg", "image/png", ""]));
        assert_eq!(normalized, vec!["image/jpeg", "image/png"]);
    }

    #[test]
    fn known_mime_types_show_supported_filter_first_then_all_files() {
        let filters = build_file_filters(&mimes(&["image/*", "video/mp4"]), true);
        assert_eq!(filters.len(), 2);
        assert_eq!(filters[0].name, SUPPORTED_FILES_FILTER_NAME);
        assert_eq!(filters[0].mime_types, vec!["image/*", "video/mp4"]);
        assert!(filters[0].patterns.is_empty());
        assert_eq!(filters[1].name, ALL_FILES_FILTER_NAME);
        assert!(filters[1].mime_types.is_empty());
        assert_eq!(filters[1].patterns, vec!["*"]);
    }

    #[test]
    fn unknown_mime_type_selects_all_files_first_so_files_are_never_hidden() {
        let filters = build_file_filters(&mimes(&["application/x-unknown-type"]), false);
        assert_eq!(filters.len(), 2);
        assert_eq!(filters[0].name, ALL_FILES_FILTER_NAME);
        assert_eq!(filters[0].patterns, vec!["*"]);
        assert_eq!(filters[1].name, SUPPORTED_FILES_FILTER_NAME);
        assert_eq!(filters[1].mime_types, vec!["application/x-unknown-type"]);
    }

    #[test]
    fn classifier_treats_registered_and_known_wildcard_types_as_known() {
        let registered = registered(&["image/jpeg", "image/png", "video/mp4"]);
        assert!(is_mime_type_known("image/jpeg", &registered));
        assert!(is_mime_type_known(" IMAGE/PNG ", &registered));
        assert!(is_mime_type_known("image/*", &registered));
        assert!(all_requested_mime_types_known(
            &mimes(&["image/jpeg", "video/mp4"]),
            &registered
        ));
        assert!(all_requested_mime_types_known(
            &mimes(&["image/*"]),
            &registered
        ));
        assert!(all_requested_mime_types_known(
            &mimes(&["*/*"]),
            &registered
        ));
        assert!(all_requested_mime_types_known(&[], &registered));
    }

    #[test]
    fn classifier_rejects_unregistered_types_and_unknown_majors() {
        let registered = registered(&["image/jpeg", "image/png", "video/mp4"]);
        assert!(!is_mime_type_known(
            "application/x-unknown-type",
            &registered
        ));
        assert!(!is_mime_type_known("image/webp", &registered));
        assert!(!is_mime_type_known("application/*", &registered));
        assert!(!is_mime_type_known("*/jpeg", &registered));
        assert!(!all_requested_mime_types_known(
            &mimes(&["image/jpeg", "application/x-unknown-type"]),
            &registered
        ));
    }

    #[test]
    fn classifier_unknown_type_together_with_builder_puts_all_files_first() {
        let registered = registered(&["image/jpeg"]);
        let requested = mimes(&["image/jpeg", "application/x-unknown-type"]);
        let all_known = all_requested_mime_types_known(&requested, &registered);
        assert!(!all_known);
        let filters = build_file_filters(&requested, all_known);
        assert_eq!(filters[0].name, ALL_FILES_FILTER_NAME);
        assert_eq!(filters[0].patterns, vec!["*"]);
    }
}
