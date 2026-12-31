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

#[cfg(target_os = "linux")]
mod platform {
    use super::build_file_filters;
    use gtk::prelude::*;
    use std::cell::RefCell;
    use std::rc::Rc;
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

    /// Returns `true` when GTK should be able to match a file for this MIME
    /// type. Top-level wildcards like `image/*` are supported by
    /// `GtkFileFilter`; exact types are looked up in the host MIME database.
    fn mime_type_known(mime: &str) -> bool {
        if let Some((major, subtype)) = mime.split_once('/') {
            if subtype == "*" {
                return !major.is_empty();
            }
        }
        gtk::gio::content_type_from_mime_type(mime).is_some()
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
            let all_requested_known = mime_types
                .iter()
                .map(|mime| mime.trim().to_ascii_lowercase())
                .filter(|mime| !mime.is_empty())
                .all(|mime| mime_type_known(&mime));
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
                let files: Vec<String> = if response == gtk::ResponseType::Accept {
                    dialog
                        .filenames()
                        .iter()
                        .filter_map(|path| path.to_str().map(str::to_owned))
                        .collect()
                } else {
                    Vec::new()
                };

                if files.is_empty() {
                    request.cancel();
                } else {
                    let refs: Vec<&str> = files.iter().map(String::as_str).collect();
                    request.select_files(&refs);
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

    fn mimes(values: &[&str]) -> Vec<String> {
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
}
