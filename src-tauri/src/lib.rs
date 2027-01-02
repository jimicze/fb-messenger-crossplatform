//! Library root for the Messenger X cross-platform desktop client.
//!
//! Registers Tauri plugins, builds the main window programmatically (so that
//! custom `initialization_script`s and `on_navigation` hooks can be attached),
//! and wires up the IPC invoke-handler.

mod commands;
#[cfg(any(target_os = "linux", test))]
mod linux_webkit;
mod services;

use tauri::menu::{MenuBuilder, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder};
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

/// Monotonically increasing counter used to generate unique window labels for
/// popup windows spawned via `window.open()` (e.g. Messenger video/audio call
/// UI).  Wraps at `u32::MAX` but that is effectively unreachable in practice.
pub(crate) static POPUP_WINDOW_COUNTER: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

// ---------------------------------------------------------------------------
// JavaScript injection scripts
// ---------------------------------------------------------------------------

/// Overrides `window.Notification` and `ServiceWorkerRegistration.showNotification`
/// so that ALL browser notification calls (main-thread and SW-registration-based)
/// are forwarded to Rust via `invoke('send_notification', …)`.
///
/// **Cesta A+B+C (v1.3.13–14):**
/// - Cesta A (diagnostika): periodic 30s health-check, SW-register hook, controllerchange
///   listener, prototype-level override logging — generates detailed diagnostics in
///   `messengerx.log` so we can pinpoint whether Messenger uses `new Notification()`,
///   `registration.showNotification()`, or a pure SW push that bypasses both.
/// - Cesta B (spekulativní fix): intercepts `ServiceWorkerRegistration.prototype.showNotification`
///   at document-start (before any Messenger JS executes) so calls from the main thread
///   via `navigator.serviceWorker.ready.then(reg => reg.showNotification(…))` are
///   forwarded to Rust instead of the browser's notification stack (which is unsupported
///   in Tauri WebViews).
/// - Cesta C: hooks `navigator.permissions.query` to always return `'granted'` for
///   the `notifications` descriptor so Messenger's permission gate doesn't block calls.
///
/// **Cesta D — postMessage bridge (v1.3.15):**
/// Tauri IPC (`window.__TAURI__.core.invoke`) only works from the main frame
/// (messenger.com origin).  Cross-origin iframes (e.g. `www.fbsbx.com` which
/// hosts Messenger's App Worker proxy page) cannot call IPC directly — the
/// capability system restricts IPC to the `main` window origin.
///
/// The bridge works in two halves:
/// 1. **In any iframe** (`window !== window.top`): `forwardToRust()` sends a
///    `postMessage` with `type: '__mx_notif__'` to `window.top` instead of
///    calling IPC directly.  On init, a `__mx_frame_init__` probe is sent so
///    the log shows which cross-origin frames received the injection.
/// 2. **In the main frame** (`window === window.top`): a `'message'` listener
///    receives those relay messages and calls `forwardToRust()` — which this
///    time succeeds via IPC because we are now in the allowed origin context.
///
/// Injected **at document-start** (before the page HTML is parsed).
pub(crate) const NOTIFICATION_OVERRIDE_SCRIPT: &str = concat!(
    r#"
(function() {

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    function jlog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[NotificationJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    function preview(value) {
        var text = String(value == null ? '' : value);
        return text.length > 120 ? text.slice(0, 117) + '...' : text;
    }

    function safeHasFocus() {
        try {
            return typeof document.hasFocus === 'function' ? document.hasFocus() : 'unknown';
        } catch(_) { return 'error'; }
    }

    // Core: forward any notification to Rust over IPC.
    // `source` is a short string that identifies which code path fired
    // (e.g. '[window.Notification]' or '[SW.proto]') so logs are easy to grep.
    //
    // **Cross-origin iframe path (Cesta D):**
    // When called from a cross-origin iframe (window !== window.top), Tauri IPC
    // is unavailable (capability restrictions).  Instead we relay the notification
    // to the main frame via postMessage; the main-frame listener (section 6) picks
    // it up and calls forwardToRust again — this time successfully via IPC.
    function forwardToRust(title, options, source) {
        var body   = (options && options.body)   ? String(options.body)   : '';
        var tag    = (options && options.tag)    ? String(options.tag)    : '';
        var silent = (options && options.silent) ? Boolean(options.silent) : false;

        if (window !== window.top) {
            // Cross-origin iframe: relay to main frame via postMessage.
            try {
                window.top.postMessage({
                    type: '__mx_notif__',
                    title: title, body: body, tag: tag, silent: silent, source: source
                }, '*');
            } catch(_) {}
            return;
        }

        // Main frame: forward directly over IPC.
        try {
            jlog(
                source + ' title='      + JSON.stringify(preview(title)) +
                ' body='       + JSON.stringify(preview(body)) +
                ' tag='        + JSON.stringify(preview(tag)) +
                ' silent='     + String(silent) +
                ' visibility=' + String(document.visibilityState) +
                ' hidden='     + String(document.hidden) +
                ' hasFocus='   + String(safeHasFocus())
            );
            window.__TAURI__.core.invoke('send_notification', {
                title: title, body: body, tag: tag, silent: silent
            }).then(function()  { jlog(source + ' IPC resolved'); })
              .catch(function(e){ jlog(source + ' IPC rejected: ' + String(e)); });
        } catch(e) {
            jlog(source + ' forwardToRust error: ' + String(e));
        }
    }

    // -----------------------------------------------------------------------
    // 0. Frame detection probe  [Cesta D — postMessage bridge]
    //    If the script is running inside a cross-origin iframe, announce the
    //    frame's hostname to the main frame so the log shows which iframes
    //    received the injection.  This is the first diagnostic for Cesta D.
    // -----------------------------------------------------------------------
    if (window !== window.top) {
        try {
            window.top.postMessage({
                type: '__mx_frame_init__',
                hostname: window.location.hostname
            }, '*');
        } catch(_) {}
    }

    // -----------------------------------------------------------------------
    // 1. window.Notification override
    //    Catches `new Notification(title, options)` calls from main-thread JS.
    // -----------------------------------------------------------------------
    window.Notification = function(title, options) {
        forwardToRust(title, options || {}, '[window.Notification]');
        return {
            close: function() {},
            addEventListener: function() {},
            removeEventListener: function() {},
            onclick: null, onerror: null, onclose: null, onshow: null
        };
    };
    window.Notification.permission = 'granted';
    window.Notification.requestPermission = function(callback) {
        jlog('requestPermission called');
        if (callback) callback('granted');
        return Promise.resolve('granted');
    };
    window.Notification.__native__ = true;
    if (window === window.top) { jlog('window.Notification override installed'); }

    // -----------------------------------------------------------------------
    // 2. ServiceWorkerRegistration.prototype.showNotification hook  [Cesta B]
    //    Messenger may call `registration.showNotification()` from the main
    //    thread (e.g. via `navigator.serviceWorker.ready.then(reg => …)`)
    //    instead of `new Notification()`.  Hooking the prototype at
    //    document-start ensures all current and future registration instances
    //    are intercepted before any Messenger JS executes.
    // -----------------------------------------------------------------------
    try {
        if (typeof ServiceWorkerRegistration !== 'undefined') {
            var _origProtoShow = ServiceWorkerRegistration.prototype.showNotification;
            ServiceWorkerRegistration.prototype.showNotification = function(title, options) {
                if (window === window.top) {
                    // Capture a 2-frame stack preview to identify which Messenger
                    // module triggered the call.  Phase M diagnostic: helps decide
                    // whether the Linux 3rd-toast is a duplicate main-thread
                    // SW.proto path or a separate SW push event.
                    var stackPreview = '';
                    try {
                        var s = (new Error('stack')).stack || '';
                        stackPreview = s.split('\n').slice(1, 4).join(' || ');
                        if (stackPreview.length > 360) stackPreview = stackPreview.slice(0, 357) + '...';
                    } catch(_) {}
                    jlog('[SW.proto] showNotification intercepted: title=' + JSON.stringify(preview(title)) +
                         ' stack=' + JSON.stringify(stackPreview));
                }
                forwardToRust(title, options || {}, '[SW.proto]');
                // Return a resolved Promise (matches the original API contract).
                // We do NOT call _origProtoShow because Tauri WebViews lack a
                // push-subscription endpoint, so the native call would silently
                // fail — and calling it would attempt a double-notification on
                // platforms where push notifications are partially supported.
                return Promise.resolve();
            };
            if (window === window.top) { jlog('ServiceWorkerRegistration.prototype.showNotification hooked'); }
        } else {
            if (window === window.top) { jlog('ServiceWorkerRegistration not available (no SW support in this WebView)'); }
        }
    } catch(e) {
        if (window === window.top) { jlog('SW proto hook failed: ' + String(e)); }
    }

    // -----------------------------------------------------------------------
    // 3. navigator.serviceWorker.register hook  [Cesta A — diagnostika]
    //    Logs every SW registration attempt (URL, scope) and fires when the
    //    active SW changes controller so we can see which SW script Messenger
    //    loads and whether it installs itself as the page controller.
    // -----------------------------------------------------------------------
    if (window === window.top) {
        try {
            if (navigator.serviceWorker) {
                // Log already-registered SWs from previous page load (persisted).
                navigator.serviceWorker.getRegistrations().then(function(regs) {
                    jlog(
                        '[SW.existing] count=' + regs.length +
                        (regs.length ? ' scope[0]=' + regs[0].scope : '')
                    );
                }).catch(function(e) { jlog('[SW.existing] getRegistrations error: ' + String(e)); });

                // Wrap register() to log every new SW registration.
                var _origRegister = navigator.serviceWorker.register.bind(navigator.serviceWorker);
                navigator.serviceWorker.register = function(scriptURL, options) {
                    jlog('[SW.register] called: scriptURL=' + String(scriptURL));
                    var p = _origRegister(scriptURL, options);
                    p.then(function(reg) {
                        jlog('[SW.register] resolved: scope=' + reg.scope + ' state=' + reg.active ? reg.active.state : 'no-active');
                    }).catch(function(e) { jlog('[SW.register] rejected: ' + String(e)); });
                    return p;
                };
                jlog('navigator.serviceWorker.register hooked');

                // Log whenever a new SW takes control of this page.
                navigator.serviceWorker.addEventListener('controllerchange', function() {
                    var ctrl = navigator.serviceWorker.controller;
                    jlog('[SW.controllerchange] new controller: ' + (ctrl ? ctrl.scriptURL : 'null') +
                         ' state=' + (ctrl ? ctrl.state : 'n/a'));
                });

                // Log current controller at startup.
                var ctrl0 = navigator.serviceWorker.controller;
                jlog('[SW.controller@init] ' + (ctrl0 ? ctrl0.scriptURL + ' state=' + ctrl0.state : 'none'));

            } else {
                jlog('navigator.serviceWorker not available');
            }
        } catch(e) {
            jlog('SW register hook failed: ' + String(e));
        }
    }

    // -----------------------------------------------------------------------
    // 4. navigator.permissions.query hook  [Cesta C — root-cause fix]
    //    WKWebView (macOS) and WebKitGTK (Linux) return state='denied' or
    //    state='prompt' for navigator.permissions.query({name:'notifications'}).
    //    Messenger consults this API before ever calling new Notification() —
    //    if the result is not 'granted' it skips the entire notification path.
    //    We intercept the call and return a fake PermissionStatus that always
    //    reports 'granted', so Messenger proceeds to fire new Notification().
    //
    //    Also intercepts 'microphone' and 'camera' — Messenger checks these
    //    before enabling 1:1 voice/video call UI.  On WKWebView / WebKitGTK
    //    without a prior user grant the Permissions API returns 'prompt' (or
    //    throws on older WebKit versions).  Messenger interprets anything other
    //    than 'granted' as "browser does not support calls" and shows the
    //    "Calls not supported on this browser" banner.
    //
    //    Returning 'granted' here does NOT bypass the OS permission dialog —
    //    getUserMedia() still triggers the system camera/mic prompt on first
    //    use.  We are only signalling to Messenger that the browser is capable
    //    so it enables the call UI rather than hiding it.
    // -----------------------------------------------------------------------
    try {
        if (navigator.permissions && typeof navigator.permissions.query === 'function') {
            var _origPermsQuery = navigator.permissions.query.bind(navigator.permissions);
            navigator.permissions.query = function(descriptor) {
                var name = descriptor && descriptor.name;
                if (name === 'notifications' || name === 'microphone' || name === 'camera') {
                    if (window === window.top) {
                        jlog('permissions.query({' + name + '}) intercepted -> returning granted');
                    }
                    return Promise.resolve({
                        state: 'granted',
                        status: 'granted',
                        onchange: null,
                        addEventListener: function() {},
                        removeEventListener: function() {},
                        dispatchEvent: function() { return false; }
                    });
                }
                return _origPermsQuery(descriptor);
            };
            if (window === window.top) { jlog('navigator.permissions.query hooked'); }
        } else {
            if (window === window.top) { jlog('navigator.permissions.query not available'); }
        }
    } catch(e) { if (window === window.top) { jlog('permissions.query hook failed: ' + String(e)); } }

    // -----------------------------------------------------------------------
    // 5. Periodic health-check every 30 s  [Cesta A — diagnostika]
    //    Emits a snapshot of all key notification signals to the Rust log so
    //    that even if no notification fires we can verify the override is still
    //    active and track SW state across the session.
    //    Only runs in the main frame (IPC not available from cross-origin iframes).
    // -----------------------------------------------------------------------
    if (window === window.top) {
        setInterval(function() {
            try {
                var notifPerm  = 'unknown';
                var nativeFlag = 'unknown';
                try {
                    notifPerm  = window.Notification ? window.Notification.permission : 'Notification-undef';
                    nativeFlag = window.Notification ? String(window.Notification.__native__) : 'Notification-undef';
                } catch(_) {}

                if (navigator.serviceWorker) {
                    navigator.serviceWorker.getRegistrations().then(function(regs) {
                        var ctrl = navigator.serviceWorker.controller;
                        jlog(
                            '[health] permission='  + notifPerm +
                            ' __native__='  + nativeFlag +
                            ' visibility=' + String(document.visibilityState) +
                            ' hasFocus='   + String(safeHasFocus()) +
                            ' sw_regs='    + regs.length +
                            ' sw_ctrl='    + (ctrl ? ctrl.scriptURL : 'none')
                        );
                    }).catch(function(e) { jlog('[health] getRegistrations error: ' + String(e)); });
                } else {
                    jlog(
                        '[health] permission='  + notifPerm +
                        ' __native__='  + nativeFlag +
                        ' visibility=' + String(document.visibilityState) +
                        ' hasFocus='   + String(safeHasFocus()) +
                        ' sw=unavailable'
                    );
                }
            } catch(e) { jlog('[health] error: ' + String(e)); }
        }, 30000);
    }

    // -----------------------------------------------------------------------
    // 6. postMessage listener — relay from cross-origin iframes  [Cesta D]
    //    Cross-origin iframes (e.g. fbsbx.com) cannot call Tauri IPC directly.
    //    forwardToRust() in those frames sends a postMessage to window.top
    //    (section 0 + modified forwardToRust above).  This listener, active
    //    only in the main frame, receives those relay messages and forwards
    //    them to Rust via IPC — which succeeds here because we are now in
    //    the messenger.com origin that is allowed by capabilities.
    // -----------------------------------------------------------------------
    if (window === window.top) {
        window.addEventListener('message', function(e) {
            if (!e.data || typeof e.data !== 'object') return;
            if (e.data.type === '__mx_notif__') {
                jlog('[postMessage] notification relay origin=' + String(e.origin) +
                     ' source=' + String(e.data.source) +
                     ' title=' + JSON.stringify(preview(String(e.data.title || ''))));
                forwardToRust(
                    e.data.title  || '',
                    { body: e.data.body || '', tag: e.data.tag || '', silent: !!e.data.silent },
                    '[postMessage<-' + String(e.data.source || '?') + ']'
                );
            }
            if (e.data.type === '__mx_frame_init__') {
                jlog('[postMessage] frame init from hostname=' + String(e.data.hostname));
            }
        });
        jlog('postMessage listener installed (main frame)');
    }

    if (window === window.top) { jlog('init complete (v"#,
    env!("CARGO_PKG_VERSION"),
    r#" A+B+C+D)'); }
})();
"#,
);

/// Watches the document `<title>` for an unread-count prefix like `(3)` and
/// forwards changes to Rust via `invoke('update_unread_count', …)`.
///
/// Also attempts to extract the first unread sender's name from the conversation
/// list so the native notification can show the sender instead of "New message".
///
/// For count > 0, the IPC send is deferred by ~500 ms so that React has time to
/// update the conversation DOM before `getFirstUnreadSenderName()` runs. Before
/// the deferred send fires, the title count is re-read; if it dropped to 0 the
/// send is skipped (stale), and if it changed the latest count is sent instead.
///
/// **Activity signature** (`activitySig`): when the unread count stays the same
/// (e.g. `(1) Messenger` → `(1) Messenger` after a second message in the same
/// conversation) the title observer alone cannot detect the new message.
///
/// `activitySeq` is bumped only when **all** of these hold:
/// - `count > 0`
/// - A DOM snapshot of likely unread conversation link candidates
///   (`getActivitySnapshot`) is non-empty and differs from `lastActivitySnapshot`
///
/// This avoids spamming the sequence counter on presence dots, typing indicators,
/// read receipts, and other high-frequency UI churn that produces characterData /
/// attribute mutations but does not represent a new message.
///
/// The MutationObserver is narrowed to `childList + subtree` only (no
/// `attributes` / `characterData`) and debounced ~400 ms.  It observes
/// the sidebar / conversation-list root — not the entire body.
///
/// **Unread candidate detection (composite heuristics):**
/// - `aria-label` contains "unread" (existing)
/// - numeric badge `<span>` inside container (existing)
/// - `font-weight >= 600` on a `span[dir="auto"]` inside the link (new)
/// - small colored dot element as an unread indicator (new)
///
/// **Signature format:** `"<count>:<seq>:<snapshot>"`
/// where `snapshot` is the first 40 chars of `lastActivitySnapshot`.
/// If `lastActivitySnapshot` is empty (no unread DOM candidates found yet),
/// `buildSig` returns `''` so Rust treats it the same as count=0 (no new
/// notification until a real snapshot is available).  This keeps the sig
/// stable across title oscillations (1→0→1) when the snapshot does not change,
/// preventing the `zero-bounce-sig-changed` Rust path from firing repeatedly.
///
/// **Zero-timer:** when count drops to 0, a ~7 s timer is started.  The
/// `lastActivitySnapshot` / `lastSentSig` baseline is preserved during that
/// window so transient title bounces don't erase it.  The state is only fully
/// reset when zero persists for >7 s **or** when the window is focused while
/// count=0 (user has seen/read the messages).  The IPC still sends
/// `activitySig=""` immediately when count=0 (empty snapshot also yields `""`).
///
/// Optimistic `lastSentSig` update: set immediately before `setTimeout` fires
/// to prevent duplicate scheduling for the same sig; cleared/reverted if the
/// delayed send is skipped because count dropped to 0.
///
/// Injected at document-start; waits for DOM via `DOMContentLoaded`.
const UNREAD_OBSERVER_SCRIPT: &str = r#"
(function() {
    var MX_SENDER_TITLE_PREFIX = '__MX_SENDER_V1__?';
    
    // Global: last known sender name from any source (DOM, title, etc.)
    var _lastKnownSender = '';
    function updateLastKnownSender(name) {
        if (name && name.length >= 1 && name.length <= 80 && name.toLowerCase() !== 'messenger') {
            _lastKnownSender = name;
        }
    }

    // F12 — open WebView DevTools for manual DOM inspection
    document.addEventListener('keydown', function(e) {
        if (e.key === 'F12') {
            e.preventDefault();
            try {
                window.__TAURI__.core.invoke('open_devtools');
            } catch(_) {}
        }
    });

    function isMxSenderBridgeTitle(title) {
        return typeof title === 'string' && title.indexOf(MX_SENDER_TITLE_PREFIX) === 0;
    }

    function emitSenderHintViaTitle(count, sender) {
        try {
            sender = String(sender || '').trim();
            // Use last known sender as fallback when DOM extraction fails
            if (sender.length < 1 && _lastKnownSender) {
                sender = _lastKnownSender;
                jlog('[SenderHint] using last-known sender: "' + sender + '"');
            }
            if (count <= 0 || sender.length < 1 || sender.length > 120) return;

            // JS->Rust invoke is unavailable from remote messenger.com on some
            // desktop WebViews.  document.title still reaches Rust via Wry's
            // native on_document_title_changed hook, so we use a short-lived
            // sentinel title as a sender-hint side channel.  The Rust title
            // handler recognizes this prefix, stores the hint, and returns early
            // without treating it as a Messenger title/count event.
            var previousTitle = document.title;
            var payload = 'count=' + encodeURIComponent(String(count))
                + '&sender=' + encodeURIComponent(sender);
            document.title = MX_SENDER_TITLE_PREFIX + payload;
            jlog('[SenderHint] emitted sentinel title with count=' + count + ' sender="' + sender + '"');
            setTimeout(function() {
                try {
                    if (isMxSenderBridgeTitle(document.title)) {
                        document.title = previousTitle;
                        jlog('[SenderHint] restored previous title');
                    }
                } catch(_) {}
            }, 300); // 300ms for reliable WebKit capture
        } catch(_) {}
    }

    function jlog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[UnreadJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    function getUnreadCountFromTitle() {
        var title = document.title;
        if (isMxSenderBridgeTitle(title)) {
            return (typeof prevTitleCount === 'number') ? prevTitleCount : 0;
        }
        var match = title.match(/^\((\d+)\)/);
        return match ? parseInt(match[1], 10) : 0;
    }

    // ---------------------------------------------------------------------------
    // Read-in-place reconciliation latch.
    //
    // Messenger keeps the `(N)` title prefix after the user reads the active
    // conversation in-place (it only rewrites the title on navigation).  When the
    // window is focused we cross-check the title against the sidebar DOM
    // (`countUnreadThreadsFromDom`) and, if the DOM shows fewer unread threads,
    // use the lower DOM value so the badge clears without a conversation switch.
    //
    // The latch remembers the title value at which we last reconciled down, so the
    // lowered value survives the window losing focus (otherwise an unfocus would
    // re-raise the badge from the still-stale title).  A genuinely new message may
    // NOT bump the title (Messenger's title count is per-open conversation), so a
    // DOM unread count that rises above the reconciled value also invalidates the
    // latch and restores notification delivery.
    // ---------------------------------------------------------------------------
    var reconciledTitleCount = -1; // title value when we last reconciled down
    var reconciledValue = -1;      // the lower (DOM-derived) value we pushed

    function clearLatchOnly() {
        reconciledTitleCount = -1;
        reconciledValue = -1;
    }

    function clearReconcileLatch() {
        clearLatchOnly();
        _lastMultiSenderDom = -1;
    }

    function effectiveUnreadCount() {
        var titleCount = getUnreadCountFromTitle();
        // Always consult the sidebar DOM.  The window title's "(N)" is the unread
        // count of the *currently-open* conversation, NOT the total number of
        // unread conversations — so a message from a second sender (while a first
        // is still unread) never raises the title past "(1)".  Counting unread
        // sidebar threads is the only reliable signal for that case.  Returns
        // -1 when the conversation list is absent (cannot be trusted).
        var domUnread = countUnreadThreadsFromDom();

        // DOM shows MORE unread threads than the title → a second/third sender.
        // Drive the effective count up so Rust sees count_increased and fires,
        // regardless of focus (an unfocused new message must still notify; a
        // focused one updates the badge).  The latch is irrelevant when rising.
        if (domUnread > titleCount) {
            // Clear only the read-in-place latch; keep _lastMultiSenderDom so
            // repeated 2 s polls do not spam identical [MultiSender] lines.
            clearLatchOnly();
            if (domUnread !== _lastMultiSenderDom) {
                _lastMultiSenderDom = domUnread;
                jlog('[MultiSender] title=' + titleCount + ' domUnread=' + domUnread
                    + ' — using DOM count (second sender not reflected in title)');
            }
            return domUnread;
        }

        if (titleCount <= 0) {
            clearReconcileLatch();
            return titleCount;
        }
        // Honour an active latch only while the DOM has NOT risen above the
        // reconciled-down value.  This covers the real-world edge case:
        // title stays stale at "(1)", user reads active chat in-place → latch=0,
        // then Bob sends a new unread thread and DOM rises back to 1 while title
        // still equals the latched title.  Returning the latched 0 there would
        // suppress Bob forever; DOM rise must invalidate the latch.
        if (reconciledTitleCount === titleCount
                && reconciledValue >= 0
                && reconciledValue < titleCount) {
            if (domUnread >= 0 && domUnread > reconciledValue) {
                var oldReconciledValue = reconciledValue;
                clearReconcileLatch();
                jlog('[ReadInPlace] latch invalidated by DOM rise title=' + titleCount
                    + ' domUnread=' + domUnread + ' reconciled=' + oldReconciledValue);
                // The title was already proven stale by the latch; when DOM rises,
                // trust the DOM count instead of re-trusting the stale title.
                return domUnread;
            }
            return reconciledValue;
        }
        var focused = false;
        try { focused = typeof document.hasFocus === 'function' && document.hasFocus(); } catch(_) {}
        if (!focused) {
            // Unfocused + no active latch → trust the title so a brand-new message
            // (DOM may not have rendered its unread marker yet) still notifies.
            return titleCount;
        }
        if (domUnread < 0) {
            return titleCount; // conversation list absent — cannot trust DOM
        }
        if (domUnread < titleCount) {
            reconciledTitleCount = titleCount;
            reconciledValue = domUnread;
            jlog('[ReadInPlace] focused; title=' + titleCount
                + ' domUnread=' + domUnread + ' — reconciling badge to DOM count');
            return domUnread;
        }
        clearReconcileLatch();
        return titleCount;
    }


    // ---------------------------------------------------------------------------
    // Composite unread-signal detection for a single link element.
    // Returns an object: { isUnread: bool, hasBadge: bool, hasBold: bool, hasDot: bool }
    // ---------------------------------------------------------------------------
    // Locale-aware unread keywords extracted from conversation text.
    // Messenger appends preview text like "Nepřečtená zpráva: ..." (CS),
    // "Unread message: ..." (EN), etc. to the conversation row.
    var UNREAD_KEYWORDS = [
        'nepřečtená zpráva', 'nepřečtená',      // Czech
        'unread message', 'unread',                // English
        'ungelesene nachricht', 'ungelesen',      // German
        'message non lu', 'non lu',              // French
        'mensaje no leído', 'no leído',          // Spanish
        'messaggio non letto', 'non letto',      // Italian
        'nieprzeczytana wiadomość', 'nieprzeczytana', // Polish
        'olvasatlan üzenet', 'olvasatlan'        // Hungarian
    ];
    function textContainsUnreadIndicator(text) {
        var t = (text || '').toLowerCase();
        for (var ki = 0; ki < UNREAD_KEYWORDS.length; ki++) {
            if (t.indexOf(UNREAD_KEYWORDS[ki]) !== -1) return true;
        }
        return false;
    }

    function detectUnreadSignals(link) {
        var ariaLabel = (link.getAttribute('aria-label') || '').trim();
        var isUnreadViaAria = ariaLabel.toLowerCase().indexOf('unread') !== -1;
        
        // Signal 0: conversation text contains unread preview (most reliable).
        // Messenger appends "Nepřečtená zpráva: ..." or "Unread message: ..."
        // to the conversation row text when there are unread messages.
        var linkText = (link.textContent || '').trim();
        var hasUnreadText = textContainsUnreadIndicator(linkText);

        // Signal 2: small numeric badge in parent container.
        var hasNumericBadge = false;
        var container = link.parentElement || link;
        var allSpans = container.querySelectorAll('span');
        for (var s = 0; s < allSpans.length; s++) {
            if (/^\d{1,3}$/.test(allSpans[s].textContent.trim())
                    && allSpans[s].children.length === 0) {
                hasNumericBadge = true;
                break;
            }
        }

        // Signal 3: font-weight >= 600 on a span[dir="auto"] inside the link.
        var hasBold = false;
        var fwMax = 0;
        var autoSpans = link.querySelectorAll('span[dir="auto"]');
        for (var b = 0; b < autoSpans.length; b++) {
            var spanText = autoSpans[b].textContent.trim();
            if (spanText.length < 1 || /^\d+$/.test(spanText)) continue;
            try {
                var fwStr = window.getComputedStyle(autoSpans[b]).fontWeight;
                var fw = (fwStr === 'bold' || fwStr === 'bolder') ? 700
                       : fwStr === 'normal' || fwStr === 'lighter' ? 400
                       : parseInt(fwStr, 10);
                if (!isNaN(fw) && fw > fwMax) fwMax = fw;
                if (!isNaN(fw) && fw >= 600) { hasBold = true; break; }
            } catch(_) {}
        }

        // Signal 4: small colored dot inside or adjacent to the link.
        var hasDot = false;
        try {
            // Check inside the link and its parent (dot may be a sibling).
            var dotScope = link.parentElement || link;
            var dotCandidates = dotScope.querySelectorAll('*');
            for (var d = 0; d < Math.min(dotCandidates.length, 40); d++) {
                var el = dotCandidates[d];
                if (el.textContent.trim().length > 0) continue;
                var rect = el.getBoundingClientRect();
                if (rect.width < 4 || rect.width > 14 || rect.height < 4 || rect.height > 14) continue;
                if (Math.abs(rect.width - rect.height) > 4) continue;
                try {
                    var bg = window.getComputedStyle(el).backgroundColor;
                    var m = bg.match(/rgba?\((\d+),\s*(\d+),\s*(\d+)/);
                    if (m) {
                        var r = parseInt(m[1],10), g = parseInt(m[2],10), bv = parseInt(m[3],10);
                        var mn = Math.min(r,g,bv), mx = Math.max(r,g,bv);
                        if (mx > 80 && (mx - mn) > 50) { hasDot = true; break; }
                    }
                } catch(_) {}
            }
        } catch(_) {}

        // Primary: unread text indicator. Fallback: dot, badge+aria, or badge+bold.
        var isUnread = hasUnreadText || hasDot || isUnreadViaAria || (hasNumericBadge && hasBold);
        
        return {
            isUnread: isUnread,
            hasUnreadText: hasUnreadText,
            hasAria: isUnreadViaAria,
            hasBadge: hasNumericBadge,
            hasBold: hasBold,
            hasDot: hasDot,
            fwMax: fwMax,
            ariaLabel: ariaLabel
        };
    }

    // ---------------------------------------------------------------------------
    // Extract name from a link that has been deemed unread.
    // Priority: aria-label first segment, then first plausible span[dir="auto"] text.
    // ---------------------------------------------------------------------------
    function extractNameFromLink(link, signals) {
        // From aria-label first segment.
        if (signals.hasAria && signals.ariaLabel.length >= 1) {
            var namePart = signals.ariaLabel.split(',')[0].trim();
            if (namePart.length >= 1 && namePart.length <= 80
                    && namePart.toLowerCase().indexOf('messenger') === -1) {
                return namePart;
            }
        }
        // From first non-numeric span[dir="auto"].
        var autoSpans = link.querySelectorAll('span[dir="auto"]');
        for (var j = 0; j < autoSpans.length; j++) {
            var text = autoSpans[j].textContent.trim();
            if (text.length >= 1 && text.length <= 80 && !/^\d+$/.test(text)
                    && text.toLowerCase().indexOf('messenger') === -1) {
                return text;
            }
        }
        return '';
    }

    // ---------------------------------------------------------------------------
    // Resolve the conversation-list root.  The unread counter must scan the
    // sidebar/list, not the whole document: broad `[role="link"][tabindex]`
    // matches unrelated controls in the active thread and can create false
    // unread counts.  Prefer semantic Messenger roots, then infer a shared
    // ancestor from thread href links.  Return null when no trusted list root
    // exists; callers then treat the DOM count as unknown (-1).
    function getConversationListRoot() {
        var anyThreadLink = 'a[href*="/t/"], a[href*="/e2ee/"], a[href*="thread_fbid"], [role="link"][tabindex]';
        var hrefThreadLink = 'a[href*="/t/"], a[href*="/e2ee/"], a[href*="thread_fbid"]';
        function distinctHrefCount(scope) {
            var seenHref = {};
            var links = scope.querySelectorAll(hrefThreadLink);
            for (var hi = 0; hi < links.length; hi++) {
                var href = links[hi].getAttribute('href') || '';
                if (href.length > 0) seenHref[href] = true;
            }
            var n = 0;
            for (var k in seenHref) {
                if (Object.prototype.hasOwnProperty.call(seenHref, k)) n++;
            }
            return n;
        }

        // Locale-aware but still conservative: explicitly chat-labeled roots may
        // use broad role-link rows because some Messenger builds omit hrefs.  The
        // generic navigation/complementary fallback below still requires real
        // thread hrefs to avoid counting unrelated controls.
        function isChatListLabel(label) {
            var l = (label || '').toLowerCase();
            var keys = [
                // English, Czech/Slovak, German, French, Spanish, Italian,
                // Portuguese, Polish, Dutch, Romanian, Hungarian, Russian,
                // Ukrainian, Croatian/Serbian/Bosnian, Slovenian, Turkish.
                'chat','konverz','zpr\u00e1v','spr\u00e1v','unterhaltung','nachricht',
                'discussion','message','mensaje','conversaci','chatta','messagg',
                'conversa','czat','wiadomo','gesprek','bericht','conversa\u021b',
                'mesaj','\u00fczenet','besz\u00e9lget','\u0447\u0430\u0442','\u0441\u043e\u043e\u0431\u0449',
                '\u043f\u043e\u0432\u0456\u0434','razgovor','poruk','sporo\u010d','sohbet'
            ];
            for (var ki = 0; ki < keys.length; ki++) {
                if (l.indexOf(keys[ki]) !== -1) return true;
            }
            return false;
        }

        try {
            var chatRoots = document.querySelectorAll('[aria-label], [aria-labelledby]');
            for (var ci = 0; ci < chatRoots.length; ci++) {
                var label = chatRoots[ci].getAttribute('aria-label') || '';
                var labelledBy = chatRoots[ci].getAttribute('aria-labelledby') || '';
                if (labelledBy) {
                    try {
                        var labelEl = document.getElementById(labelledBy);
                        if (labelEl) label += ' ' + (labelEl.textContent || '');
                    } catch(_) {}
                }
                if (chatRoots[ci] && isChatListLabel(label) && chatRoots[ci].querySelector(anyThreadLink)) {
                    return chatRoots[ci];
                }
            }

            var roots = document.querySelectorAll('[role="navigation"], [role="complementary"], nav');
            for (var ri = 0; ri < roots.length; ri++) {
                // Require real thread hrefs for generic semantic roots.  Broad
                // role links inside navigation/complementary can be unrelated
                // controls; allowing them here reintroduces false unread counts.
                if (roots[ri] && distinctHrefCount(roots[ri]) > 0) {
                    return roots[ri];
                }
            }

            // Some Messenger builds use [role="list"] or [role="listbox"] for the
            // conversation list (neither navigation nor complementary role).
            // Require at least 2 distinct thread hrefs to avoid picking up small
            // lists of unrelated items.
            var listRoots = document.querySelectorAll('[role="list"], [role="listbox"]');
            for (var lri = 0; lri < listRoots.length; lri++) {
                if (listRoots[lri] && distinctHrefCount(listRoots[lri]) >= 2) {
                    return listRoots[lri];
                }
            }

            // Some Messenger builds expose no semantic navigation root.  Infer a
            // scoped root from real thread hrefs (not broad role links) by walking
            // up until an ancestor contains the visible thread-link cluster.  Never
            // return document.body; body-scope is exactly what causes false counts.
            // Also include the /messages/ URL pattern (used by some Messenger builds).
            var extHrefThreadLink = hrefThreadLink + ', a[href*="/messages/"]';
            var hrefLinks = document.querySelectorAll(extHrefThreadLink);
            var totalDistinctHrefs = distinctHrefCount(document);
            for (var li = 0; li < hrefLinks.length; li++) {
                var node = hrefLinks[li].parentElement;
                // Increased depth from 10 → 15 to handle deeper nesting in
                // newer Messenger React renders.
                for (var depth = 0; depth < 15 && node && node !== document.body; depth++) {
                    var count = distinctHrefCount(node);
                    if (count >= Math.min(2, totalDistinctHrefs)) {
                        return node;
                    }
                    node = node.parentElement;
                }
            }
            if (hrefLinks.length === 1) {
                return hrefLinks[0].parentElement || hrefLinks[0];
            }
        } catch(_) {}
        return null;
    }

    // ---------------------------------------------------------------------------
    // DOM Diagnostic — logs what elements exist in the conversation area.
    // Called once per session to understand Messenger's current DOM structure.
    // ---------------------------------------------------------------------------
    var _mxDomDiagLogged = false;
    function logDomDiagnostic() {
        if (_mxDomDiagLogged) return;
        _mxDomDiagLogged = true;
        try {
            jlog('[Diag] === DOM Diagnostic Start ===');
            jlog('[Diag] URL: ' + window.location.href);
            jlog('[Diag] Viewport: ' + window.innerWidth + 'x' + window.innerHeight);
            
            // Strategy 1: Total clickable elements
            var allClickables = document.querySelectorAll('[role="button"], [role="link"], a, button');
            jlog('[Diag] Total clickable elements: ' + allClickables.length);
            
            // Strategy 2: Find scroll containers (virtual lists hide items outside viewport)
            var scrollContainers = document.querySelectorAll('*');
            var scrollCount = 0;
            for (var sci = 0; sci < scrollContainers.length; sci++) {
                var el = scrollContainers[sci];
                var style = window.getComputedStyle(el);
                if (style.overflowY === 'auto' || style.overflowY === 'scroll' || 
                    style.overflow === 'auto' || style.overflow === 'scroll') {
                    scrollCount++;
                    if (scrollCount <= 3) {
                        jlog('[Diag] Scroll container #' + scrollCount + ': ' + el.tagName + 
                             ' class=' + (el.className || '').split(' ')[0] + 
                             ' children=' + el.children.length);
                    }
                }
            }
            jlog('[Diag] Total scroll containers: ' + scrollCount);
            
            // Strategy 3: Check for sidebar navigation tabs
            var chatTab = document.querySelector('[aria-label="Chaty"], [aria-label="Chats"]');
            if (chatTab) {
                jlog('[Diag] Found Chaty/Chats tab');
                // Check if clicking it reveals a sidebar drawer
                try {
                    chatTab.click();
                    jlog('[Diag] Clicked Chaty/Chats tab to reveal sidebar');
                } catch(e) {
                    jlog('[Diag] Could not click Chaty/Chats tab: ' + e.message);
                }
            }
            
            // Strategy 4: Check for Messenger drawer / sidebar
            var drawer = document.querySelector('[role="dialog"]') || 
                        document.querySelector('[role="drawer"]');
            if (drawer) {
                jlog('[Diag] Found drawer/dialog element');
            }
            
            // Strategy 5: Find all <a> tags with /t/ hrefs
            var threadLinks = document.querySelectorAll('a[href*="/t/"]');
            jlog('[Diag] Found ' + threadLinks.length + ' <a> tags with /t/ href');
            if (threadLinks.length > 0) {
                for (var tli = 0; tli < Math.min(threadLinks.length, 5); tli++) {
                    var href = threadLinks[tli].getAttribute('href') || '';
                    var rect = threadLinks[tli].getBoundingClientRect();
                    jlog('[Diag] Link #' + tli + ': href=' + href.slice(0, 50) + 
                         ' visible=' + (rect.width > 0 && rect.height > 0));
                }
            }
            
            // Strategy 6 (removed): a full-page HTML snapshot used to be
            // saved here on the first unread scan. It could contain private
            // conversations, was written outside the `snapshots/` cache
            // directory and survived logout/clear-data. Diagnostics now stay
            // in the log only.

            jlog('[Diag] === DOM Diagnostic End ===');
            
        } catch(e) {
            jlog('[Diag] Error: ' + e.message);
        }
    }

    // getAllThreadLinks() — finds conversation thread elements.
    // Searches the ENTIRE document (not just a scoped root) because Messenger
    // changes DOM structure frequently and root detection often fails.
    // Navigation tabs are excluded by content-based filters.
    // ---------------------------------------------------------------------------
    function getAllThreadLinks() {
        // Run DOM diagnostic on first call
        logDomDiagnostic();
        var seen = {};
        var result = [];
        // Always search entire document — root detection is unreliable with
        // Messenger's dynamic React renders and virtual scrolling.
        var searchRoot = document;

        // Try several generic selector families.  Facebook changes element types
        // (<a>, <div>, <button>), roles and attributes frequently; covering
        // multiple families makes the scan resilient.
        var selectorFamilies = [
            // Family 1: elements with href pointing to a thread path.
            // Navigation tabs also match these, so we filter them below.
            'a[href*="/t/"]',
            'a[href*="/e2ee/"]',
            // Family 2: generic interactive elements.
            '[role="link"]',
            '[role="button"]',
            // Family 3: elements with Messenger-specific data attributes.
            '[data-testid="conversation"]',
            '[data-testid="thread"]'
        ];

        // Returns true for navigation tabs that should be ignored.
        function isNavigationTab(node) {
            var href = (node.getAttribute('href') || '');
            var aria = (node.getAttribute('aria-label') || '').toLowerCase().trim();

            // Tabs carry focus_target or known section paths.
            if (href.indexOf('focus_target') !== -1) return true;
            if (href.indexOf('/marketplace/') !== -1) return true;
            if (href.indexOf('/requests/')    !== -1) return true;
            if (href.indexOf('/archived/')     !== -1) return true;

            // Known tab labels (English + Czech + a few others).
            var tabNames = ['chats','chaty','marketplace','requests','žádosti',
                            'archived','archivovat'];
            if (tabNames.indexOf(aria) !== -1) return true;

            // Total-unread summary label, e.g. "Chaty · 1 nepřečtených"
            if (aria.indexOf('nepřečtených') !== -1) return true;
            if (aria.indexOf('unread') !== -1) return true;

            return false;
        }

        // Returns true for non-<a> elements that look like conversation rows.
        // <a> tags with thread hrefs are accepted even with empty direct
        // textContent because the sender name / preview lives in descendants.
        function looksLikeConversation(node) {
            var text = (node.textContent || '').trim();

            // Too short → not a conversation (name + preview is always longer).
            if (text.length < 5) return false;

            // Must contain some non-numeric, non-symbol text.
            if (!/[a-zA-Z\u00C0-\u017F]/.test(text)) return false;

            return true;
        }

        for (var si = 0; si < selectorFamilies.length; si++) {
            try {
                var nodes = searchRoot.querySelectorAll(selectorFamilies[si]);
                for (var ni = 0; ni < nodes.length; ni++) {
                    var node = nodes[ni];

                    if (isNavigationTab(node)) continue;

                    var tag = node.tagName.toLowerCase();
                    var href = node.getAttribute('href') || '';

                    // Accept <a> tags with role="link" inside conversation root
                    // (Messenger uses various href patterns, not just /t/).
                    var role = node.getAttribute('role') || '';
                    var isThreadAnchor = (tag === 'a') && (role === 'link');

                    if (!isThreadAnchor && !looksLikeConversation(node)) continue;

                    // Stable de-duplication key — normalize href by stripping
                    // query params so the same conversation isn't counted twice.
                    var key = isThreadAnchor
                        ? ('href:' + href.replace(/\?.*$/, ''))
                        : (node.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 80)
                          || ('idx:' + si + ':' + ni);
                    if (!seen[key]) {
                        seen[key] = true;
                        result.push(node);
                    }
                }
            } catch(_) {}
        }

        // Fallback: if no conversations found via selectors, try finding them
        // by looking for parent elements of span[dir="auto"] (sender name spans).
        // Conversation rows always contain at least one such span.
        if (result.length === 0) {
            try {
                var spans = searchRoot.querySelectorAll('span[dir="auto"]');
                var convParents = {};
                for (var spi = 0; spi < Math.min(spans.length, 30); spi++) {
                    var sp = spans[spi];
                    var parent = sp.parentElement;
                    // Walk up a few levels to find the conversation container
                    for (var up = 0; up < 4 && parent && parent !== searchRoot; up++) {
                        var pt = (parent.textContent || '').trim();
                        // Must have substantial text (name + preview) and contain letters
                        if (pt.length >= 10 && /[a-zA-Z\u00C0-\u017F]/.test(pt)) {
                            var pKey = pt.slice(0, 60);
                            if (!convParents[pKey]) {
                                convParents[pKey] = true;
                                result.push(parent);
                                break;
                            }
                        }
                        parent = parent.parentElement;
                    }
                }
            } catch(_) {}
        }

        // Throttled diagnostic logging — only log when result count changes
        // or at most once every 30 seconds to avoid log spam.
        var _gatlLastLog = window._gatlLastLog || { count: -1, time: 0 };
        var now = Date.now();
        if (result.length !== _gatlLastLog.count || (now - _gatlLastLog.time) > 30000) {
            _gatlLastLog.count = result.length;
            _gatlLastLog.time = now;
            window._gatlLastLog = _gatlLastLog;
            if (result.length === 0) {
                var rejectedSample = [];
                var allLinks = searchRoot.querySelectorAll('a[href*="/t/"], a[href*="/e2ee/"]');
                for (var ri = 0; ri < Math.min(allLinks.length, 5); ri++) {
                    var rLink = allLinks[ri];
                    var rHref = rLink.getAttribute('href') || '';
                    var rAria = rLink.getAttribute('aria-label') || '';
                    var rRole = rLink.getAttribute('role') || '';
                    var rTag = rLink.tagName.toLowerCase();
                    rejectedSample.push(rTag + ' role=' + rRole + ' href=' + rHref.slice(0, 30) + ' aria="' + rAria.slice(0, 20) + '"');
                }
                jlog('[Unread] getAllThreadLinks() returned 0. Sample rejected links: ' + rejectedSample.join(' | '));
            } else {
                var diag = [];
                for (var di = 0; di < Math.min(result.length, 3); di++) {
                    var t = (result[di].textContent || '').trim().slice(0, 40);
                    diag.push('"' + t + '"');
                }
                jlog('[Unread] getAllThreadLinks() returned ' + result.length +
                     ' conversation(s): ' + diag.join(' | '));
            }
        }

        return result;
    }

    // ---------------------------------------------------------------------------
    // countUnreadThreadsFromDom() — count conversation threads that still show an
    // unread signal in the sidebar DOM.
    //
    // Why: Messenger keeps the `(N)` prefix in document.title even after the user
    // reads the active conversation *in-place* (it only rewrites the title on
    // navigation / conversation switch).  The sidebar DOM, however, drops the
    // unread markers (bold / badge / dot) for a thread as soon as it is read.
    // Counting unread thread links therefore reflects the real unread state sooner
    // than the title does, letting the badge clear without a conversation switch.
    //
    // Returns -1 ("unknown") when no thread links are found in the DOM at all
    // (e.g. the Messenger SPA has not rendered the list yet).  When
    // getAllThreadLinks() returns links — even via its document-level fallback —
    // we return the number of those links that currently show an unread signal.
    // A return of 0 means "list found, nothing unread" and allows callers to
    // reconcile the badge down; -1 means "cannot determine" and preserves the
    // current badge to avoid false-positive clears.
    //
    // PERFORMANCE NOTE: this walks every sidebar thread link and calls
    // getComputedStyle per span — it forces layout.  Called every 2 s via the
    // poll when effectiveUnreadCount is invoked.  The early return below
    // (links.length === 0) keeps the idle cost near-zero when the list is not in
    // the DOM; when the list is present the cost is proportional to the number
    // of visible conversations (~20–30 on a typical screen).  If jank is observed
    // on low-end hardware, consider reducing the poll frequency or adding an
    // RAF-gated debounce before the scan.
    // ---------------------------------------------------------------------------
    function countUnreadThreadsFromDom() {
        try {
            var links = getAllThreadLinks();
            if (links.length === 0) return -1; // no thread links found at all
            var n = 0;
            var unreadNames = [];
            for (var i = 0; i < links.length; i++) {
                try {
                    var sig = detectUnreadSignals(links[i]);
                    if (sig.isUnread) {
                        n++;
                        // Log first few unread conversation names for debugging
                        if (unreadNames.length < 3) {
                            var name = extractNameFromLink(links[i], sig);
                            if (name) unreadNames.push(name);
                        }
                    }
                } catch(_) {}
            }
            // Throttled logging — only log when unread count changes or >0.
            var _cutdLastLog = window._cutdLastLog || { count: -1, time: 0 };
            var now2 = Date.now();
            if (n !== _cutdLastLog.count || (now2 - _cutdLastLog.time) > 30000) {
                _cutdLastLog.count = n;
                _cutdLastLog.time = now2;
                window._cutdLastLog = _cutdLastLog;
                if (n > 0) {
                    jlog('[Unread] countUnreadThreadsFromDom: ' + n + ' unread out of ' + links.length + ' links. Unread: ' + unreadNames.join(', '));
                } else if (n === 0) {
                    jlog('[Unread] countUnreadThreadsFromDom: 0 unread (all read)');
                }
            }
            return n;
        } catch(_) {
            return -1;
        }
    }

    // Does NOT fall back to the first conversation; that risks wrong sender name.
    // Uses expanded link selectors via getAllThreadLinks().
    // ---------------------------------------------------------------------------
    function getFirstUnreadSenderName() {
        var diag = { totalLinks: 0, scanned: 0, unreadHits: 0, picked: '' };
        try {
            var links = getAllThreadLinks();
            diag.totalLinks = links.length;
            for (var i = 0; i < links.length; i++) {
                diag.scanned++;
                var link = links[i];
                var sig = detectUnreadSignals(link);
                if (!sig.isUnread) continue;
                
                diag.unreadHits++;
                var name = extractNameFromLink(link, sig);
                if (name.length >= 1) {
                    diag.picked = name;
                    updateLastKnownSender(name);
                    // Only log when we find a sender (not on every poll).
                    jlog('[Sender] found="' + name + '" in ' + diag.scanned + ' scanned');
                    return name;
                }
            }
        } catch(e) {
            jlog('[Sender] EXCEPTION: ' + (e && e.message ? e.message : String(e)));
        }
        
        // Fallback: use last known sender from previous successful DOM extraction.
        if (_lastKnownSender) {
            return _lastKnownSender;
        }
        
        return '';
    }

    // ---------------------------------------------------------------------------
    // Activity snapshot — best-effort fingerprint of plausible unread DOM content.
    //
    // Returns '' when count === 0 or when no meaningful unread text can be found
    // (prevents UI-only mutations from bumping the sequence).
    //
    // Uses composite unread-signal detection (aria + badge + bold + dot).
    // Throttled diagnostics when 0 candidates found.
    // Uses getAllThreadLinks() for expanded selector coverage.
    // ---------------------------------------------------------------------------
    var _lastDiagCount = -1;
    var _lastDiagLinkCount = -1;
    var _lastDiagTs = 0;

    // ---------------------------------------------------------------------------
    // Thread mutation sequence — counts meaningful DOM additions in the active
    // thread area so that follow-up messages from the same author (no sidebar
    // change) still cause activitySig to change while the app is unfocused.
    //
    // Design:
    //  - threadMutSeq is a monotonically increasing integer, appended as "||M<n>"
    //    to the activity snapshot when > 0.
    //  - tryBumpThreadMutSeq() is called from the thread MutationObserver callback
    //    with the accumulated mutation records.  It bumps only when:
    //      1. currentCount > 0 (unread messages exist)
    //      2. cooldown since last bump has passed (THREAD_MUT_COOLDOWN_MS)
    //      3. session budget not exceeded (THREAD_MUT_MAX_PER_SESSION)
    //      4. at least one added node has meaningful text/content and is NOT a
    //         date/time label or system message label (deepHasSubstance check).
    //  - threadMutSeq and lastThreadMutSeqAt are reset in resetActivityState().
    //
    // The old getThreadFingerprint() text snapshot is replaced by this counter.
    // Date/time labels that previously created a "stable but misleading" snapshot
    // (e.g. rows=1 last="2:07") can no longer affect activitySig.
    // ---------------------------------------------------------------------------
    var THREAD_MUT_COOLDOWN_MS = 1200;
    var THREAD_MUT_MAX_PER_SESSION = 120;
    var threadMutSeq = 0;
    var lastThreadMutSeqAt = 0;

    // Diagnostics for thread root — capped to avoid log spam.
    var _threadDiagSampleCount = 0;
    var _threadDiagMaxSamples = 6;
    var _threadDiagLastTs = 0;
    var _threadDiagThrottleMs = 15000;

    function emitThreadDiag(threadRoot) {
        try {
            var now = Date.now();
            if (_threadDiagSampleCount >= _threadDiagMaxSamples) return;
            if ((now - _threadDiagLastTs) < _threadDiagThrottleMs) return;
            _threadDiagSampleCount++;
            _threadDiagLastTs = now;
            var roleMain = document.querySelectorAll('[role="main"]').length;
            var rolePresentation = document.querySelectorAll('[role="presentation"]').length;
            var msgTable = document.querySelectorAll('[data-scope="messages_table"]').length;
            var shadowHosts = 0;
            try {
                var all = (threadRoot || document.body).querySelectorAll('*');
                for (var si2 = 0; si2 < Math.min(all.length, 200); si2++) {
                    if (all[si2].shadowRoot) shadowHosts++;
                }
            } catch(_) {}
            jlog('[ThreadDiag #' + _threadDiagSampleCount + '] '
                + 'role=main:' + roleMain
                + ' role=presentation:' + rolePresentation
                + ' messages_table:' + msgTable
                + ' shadowHosts:' + shadowHosts
                + (threadRoot ? ' root=' + (threadRoot.getAttribute('data-scope') || threadRoot.getAttribute('role') || threadRoot.tagName) : ' root=none'));
        } catch(_) {}
    }

    // Returns true if text looks like a date, time, or system/event label
    // rather than an actual chat message.
    function isDateOrSystemLabelText(txt) {
        if (!txt || txt.length === 0) return true;
        // Pure time: "2:07", "8:41 AM", "12:00 PM", "Ne 8:41", "So 12:00"
        // Day-time prefix: two-letter or three-letter day abbreviation + time
        if (/^[A-Za-z\u00C0-\u024F]{1,3}\s+\d{1,2}:\d{2}/.test(txt)) return true;
        if (/^\d{1,2}:\d{2}(\s*(AM|PM))?$/.test(txt)) return true;
        // Common day/date labels: "Monday", "Yesterday", "Today", short dates
        if (/^(Today|Yesterday|Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday)$/i.test(txt)) return true;
        // Short numeric date: "1/2", "12.3.", "Apr 2"
        if (/^\d{1,2}[./]\d{1,2}\.?$/.test(txt)) return true;
        if (/^[A-Za-z]{3}\s+\d{1,2}$/.test(txt)) return true;
        // Single emoji or punctuation only
        if (/^[\u2000-\uFFFF\s.,:!?]{1,3}$/.test(txt)) return true;
        // Typing indicator patterns
        if (/^[.\u2026]{1,5}$/.test(txt)) return true;
        return false;
    }

    // Returns true if an added DOM node has substantial content:
    // - Is an element with non-trivial inner text that is not a date/system label.
    // - OR is a non-empty text node child of such an element.
    function nodeHasSubstance(node) {
        try {
            if (node.nodeType === 3) {
                // Text node
                var t = node.textContent.replace(/\s+/g, ' ').trim();
                return t.length >= 2 && !isDateOrSystemLabelText(t);
            }
            if (node.nodeType !== 1) return false;
            // Element node: check its text content
            var txt = node.textContent.replace(/\s+/g, ' ').trim();
            if (txt.length < 2 || txt.length > 600) return false;
            if (isDateOrSystemLabelText(txt)) return false;
            // Skip obvious typing indicators
            if (/^[.\u2026\s]{1,5}$/.test(txt)) return false;
            return true;
        } catch(_) { return false; }
    }

    // deepHasSubstance: like nodeHasSubstance but also checks descendants up to
    // `depth` levels deep. Allows wrapper nodes to pass if their children have
    // meaningful content. Skips date/time/system labels and typing indicators.
    function deepHasSubstance(node, depth) {
        if (depth === undefined) depth = 3;
        if (nodeHasSubstance(node)) return true;
        if (depth <= 0 || node.nodeType !== 1) return false;
        try {
            var children = node.childNodes;
            for (var ci = 0; ci < Math.min(children.length, 12); ci++) {
                if (deepHasSubstance(children[ci], depth - 1)) return true;
            }
        } catch(_) {}
        return false;
    }

    // Called from the thread MutationObserver callback (after debounce).
    // Bumps threadMutSeq if conditions are met, returns true if bumped.
    function tryBumpThreadMutSeq(mutationsList, currentCount) {
        if (currentCount <= 0) {
            // jlog('[ThreadMut] skip: count=0');
            return false;
        }
        var now = Date.now();
        if ((now - lastThreadMutSeqAt) < THREAD_MUT_COOLDOWN_MS) {
            jlog('[ThreadMut] skip: cooldown remaining=' + (THREAD_MUT_COOLDOWN_MS - (now - lastThreadMutSeqAt)) + 'ms');
            return false;
        }
        if (threadMutSeq >= THREAD_MUT_MAX_PER_SESSION) {
            jlog('[ThreadMut] skip: budget exhausted (' + THREAD_MUT_MAX_PER_SESSION + ')');
            return false;
        }
        // Check for at least one meaningful added node using deepHasSubstance
        var foundSubstantial = false;
        for (var mi = 0; mi < mutationsList.length && !foundSubstantial; mi++) {
            var added = mutationsList[mi].addedNodes;
            for (var ai = 0; ai < added.length && !foundSubstantial; ai++) {
                if (deepHasSubstance(added[ai], 3)) {
                    foundSubstantial = true;
                }
            }
        }
        if (!foundSubstantial) {
            jlog('[ThreadMut] skip: no substantial added nodes in ' + mutationsList.length + ' mutations');
            return false;
        }
        threadMutSeq++;
        lastThreadMutSeqAt = now;
        jlog('[ThreadMut] bumped seq=' + threadMutSeq + ' count=' + currentCount);
        return true;
    }

    function getActivitySnapshot(count) {
        if (count === 0) return '';
        try {
            var parts = [];
            var links = getAllThreadLinks();
            var checked = 0;
            for (var i = 0; i < links.length && checked < 5; i++) {
                var link = links[i];
                var signals = detectUnreadSignals(link);
                if (!signals.isUnread) continue;
                checked++;
                // Normalise: aria-label if available, else first dir="auto" span text.
                var label = '';
                if (signals.hasAria && signals.ariaLabel.length >= 2
                        && signals.ariaLabel.length <= 200) {
                    label = signals.ariaLabel;
                } else {
                    var autoSpans = link.querySelectorAll('span[dir="auto"]');
                    for (var j = 0; j < autoSpans.length; j++) {
                        var t = autoSpans[j].textContent.replace(/\s+/g, ' ').trim();
                        if (t.length >= 2 && t.length <= 100 && !/^\d+$/.test(t)) {
                            label = t;
                            break;
                        }
                    }
                }
                if (label.length >= 2) {
                    parts.push(label.slice(0, 100));
                }
            }
            if (parts.length === 0) {
                // Throttled diagnostics: log only when count/linkCount changes or >5 s elapsed.
                var now = Date.now();
                if (count !== _lastDiagCount
                        || links.length !== _lastDiagLinkCount
                        || (now - _lastDiagTs) > 5000) {
                    _lastDiagCount = count;
                    _lastDiagLinkCount = links.length;
                    _lastDiagTs = now;
                    var diagParts = [];
                    for (var di = 0; di < Math.min(links.length, 5); di++) {
                        var dl = links[di];
                        var dhref = (dl.getAttribute('href') || '').slice(0, 40);
                        var daria = (dl.getAttribute('aria-label') || '').slice(0, 60);
                        var dspans = dl.querySelectorAll('span[dir="auto"]');
                        var dspan0 = dspans.length > 0
                            ? dspans[0].textContent.trim().slice(0, 30) : '';
                        var dsig = detectUnreadSignals(dl);
                        var dfw = '';
                        if (dspans.length > 0) {
                            try {
                                dfw = window.getComputedStyle(dspans[0]).fontWeight;
                            } catch(_) { dfw = '?'; }
                        }
                        diagParts.push('[' + di + '] href=' + dhref
                            + ' aria=' + JSON.stringify(daria)
                            + ' span0=' + JSON.stringify(dspan0)
                            + ' fw=' + dfw
                            + ' badge=' + dsig.hasBadge
                            + ' bold=' + dsig.hasBold
                            + ' dot=' + dsig.hasDot);
                    }
                    jlog('[Activity] 0 candidates count=' + count
                        + ' links=' + links.length
                        + (diagParts.length ? '\n  ' + diagParts.join('\n  ') : ''));
                }
                // Append mutation counter (if any) so same-author follow-ups
                // still change the snapshot even with 0 sidebar candidates.
                if (threadMutSeq > 0) {
                    return '||M' + threadMutSeq;
                }
                return '';
            }
            var joined = parts.join('|').slice(0, 260);
            // Append thread mutation counter when it has been bumped.
            if (threadMutSeq > 0) {
                joined = (joined + '||M' + threadMutSeq).slice(0, 300);
            }
            jlog('[Activity] snapshot candidates=' + parts.length
                + (threadMutSeq > 0 ? ' +M' + threadMutSeq : '')
                + ' snapshot=' + JSON.stringify(joined.slice(0, 80)));
            return joined;
        } catch(e) { jlog('[Activity] getActivitySnapshot failed: ' + String(e)); }
        return '';
    }

    // ---------------------------------------------------------------------------
    // Activity signature tracking.
    //
    // `activitySeq` is bumped ONLY when count > 0 AND the DOM snapshot has
    // changed from `lastActivitySnapshot`.  This prevents high-frequency UI
    // mutations (presence dots, typing, read-receipts) from spamming the counter.
    //
    // Signature format: "<count>:<seq>:<snapshot>"
    //   - snapshot: first 40 chars of lastActivitySnapshot, or '' when empty.
    //     An empty snapshot produces an empty sig (same as count=0) so that
    //     title oscillation (1→0→1) with no snapshot change does not alter
    //     the sig and cannot trigger repeated notifications.
    //   - When snapshot is non-empty and changes (new message in same count),
    //     activitySeq is incremented so the sig changes and Rust will notify.
    //
    // Zero-timer: when count drops to 0, preserve baseline for ~7 s so transient
    // title bounces don't erase it.  Reset fully only after 7 s or when focused.
    // ---------------------------------------------------------------------------
    var activitySeq = 0;
    var lastActivitySnapshot = '';
    var lastSentSig = '';
    var activityDebounceTimer = null;
    var zeroTimer = null;
    var lastRisingEdgeBucket = 0;   // set on 0→positive transition — logged only, not in sig
    var prevTitleCount = 0;         // track previous count for rising-edge logging
    var _lastMultiSenderDom = -1;   // throttle [MultiSender] log to only fire when domUnread changes

    function coarseBucket() {
        return Math.floor(Date.now() / 2000);
    }

    // Call this whenever count transitions from 0 → positive.
    function markRisingEdge(newCount) {
        if (prevTitleCount === 0 && newCount > 0) {
            lastRisingEdgeBucket = coarseBucket();
            jlog('[Activity] risingEdge bucket=' + lastRisingEdgeBucket);
        }
        prevTitleCount = newCount;
    }

    // Build sig. Format: "<count>:<seq>:<snapshot>"
    // Returns '' when count === 0 OR when lastActivitySnapshot is empty
    // (no unread DOM candidates yet).  An empty sig is stable across title
    // oscillations so Rust will not fire zero-bounce-sig-changed repeatedly.
    function buildSig(count) {
        if (count === 0) return '';
        if (lastActivitySnapshot.length === 0) return '';
        var sig = count + ':' + activitySeq + ':' + lastActivitySnapshot.slice(0, 40);
        return sig;
    }

    // Soft reset: clear seq/snapshot but keep lastSentSig so Rust doesn't re-notify.
    // Called after the zero-timer fires or on focused-zero.
    function resetActivityState() {
        activitySeq = 0;
        lastActivitySnapshot = '';
        lastSentSig = '';
        lastRisingEdgeBucket = 0;
        prevTitleCount = 0;
        threadMutSeq = 0;
        lastThreadMutSeqAt = 0;
        _threadDiagSampleCount = 0;
        _threadDiagLastTs = 0;
        // Only drop the read-in-place latch when the title itself has returned to
        // 0.  If the title still shows "(N)" (Messenger keeps the prefix after an
        // in-place read until navigation), clearing the latch here would let the
        // next unfocused poll re-raise the badge from the stale title — exactly
        // the bug the latch prevents.  When the title is genuinely 0 the latch is
        // a no-op anyway (effectiveUnreadCount clears it on titleCount<=0).
        if (getUnreadCountFromTitle() <= 0) {
            clearReconcileLatch();
        }
        if (activityDebounceTimer !== null) {
            clearTimeout(activityDebounceTimer);
            activityDebounceTimer = null;
        }
        if (zeroTimer !== null) {
            clearTimeout(zeroTimer);
            zeroTimer = null;
        }
        jlog('[Activity] resetActivityState — seq/snapshot/sig/threadMut cleared');
    }

    // Called when count becomes 0. Starts zero-timer but does NOT immediately
    // clear baseline so transient bounces don't lose it.
    function scheduleZeroReset() {
        if (zeroTimer !== null) return; // already pending
        zeroTimer = setTimeout(function() {
            zeroTimer = null;
            var currentCount = getUnreadCountFromTitle();
            if (currentCount === 0) {
                jlog('[Activity] zeroTimer fired — resetting baseline (zero persisted)');
                resetActivityState();
            } else {
                jlog('[Activity] zeroTimer fired but count=' + currentCount + ' — keeping baseline');
            }
        }, 7000);
        jlog('[Activity] zeroTimer scheduled (7 s)');
    }

    // Cancel the zero-timer when count goes back positive (bounce recovery).
    function cancelZeroTimer() {
        if (zeroTimer !== null) {
            clearTimeout(zeroTimer);
            zeroTimer = null;
            jlog('[Activity] zeroTimer cancelled (count went positive)');
        }
    }

    function refreshActivitySnapshot() {
        // Use the EFFECTIVE count (title OR sidebar DOM), not the raw title.
        // The title's "(N)" only reflects the open conversation, so a second
        // unread sender leaves it at "(1)"/absent and the snapshot would never
        // refresh — leaving activity_sig empty and the new sender undetected.
        var currentCount = effectiveUnreadCount();
        if (currentCount === 0) return;
        var snap = getActivitySnapshot(currentCount);
        if (snap.length === 0) return;
        if (snap !== lastActivitySnapshot) {
            if (lastActivitySnapshot.length === 0) {
                // Establish a baseline only. The first non-empty snapshot often
                // appears after the count-triggered notification already fired;
                // treating that as new activity would duplicate the first alert.
                lastActivitySnapshot = snap;
                // Update lastSentSig to the baseline sig so the polling fallback
                // does not immediately fire a duplicate because sig became non-empty
                // after the count-increase notification already went out.
                lastSentSig = buildSig(currentCount);
                jlog('[Activity] baseline established count=' + currentCount
                    + ' snapshot=' + JSON.stringify(snap.slice(0, 60))
                    + ' baselineSig=' + JSON.stringify(lastSentSig));
                return;
            }
            lastActivitySnapshot = snap;
            activitySeq++;
            jlog('[Activity] activitySeq=' + activitySeq
                + ' count=' + currentCount
                + ' snapshot=' + JSON.stringify(snap.slice(0, 60)));
        }
    }

    // ---------------------------------------------------------------------------
    // Shared mutation callback path for all observers (sidebar, thread, body
    // fallback, shadow DOM).  Accumulates mutations into _pendingThreadMutations
    // and drives the debounce+bump path.
    // ---------------------------------------------------------------------------
    var _pendingThreadMutations = [];
    var _threadMutDebounceTimer = null;

    // Pre-filter for body-level fallback observer: only pass mutations that
    // are plausibly relevant (ancestors include thread/main/messages_table/
    // presentation roles, or the target itself is a thread-related role).
    function _isRelevantMutation(mutation) {
        try {
            var node = mutation.target;
            for (var depth = 0; depth < 8 && node && node !== document.body; depth++) {
                var role = node.getAttribute ? (node.getAttribute('role') || '') : '';
                var ds = node.getAttribute ? (node.getAttribute('data-scope') || '') : '';
                if (role === 'main' || role === 'presentation' || role === 'complementary'
                        || role === 'navigation' || ds === 'messages_table') {
                    return true;
                }
                node = node.parentElement;
            }
        } catch(_) {}
        return false;
    }

    function _processMutationBatch(mutationsList, fromSource) {
        // Accumulate mutations for the debounce window.
        for (var i = 0; i < mutationsList.length; i++) {
            _pendingThreadMutations.push(mutationsList[i]);
        }
        // Debounce: wait THREAD_MUT_COOLDOWN_MS before processing.
        if (_threadMutDebounceTimer !== null) {
            clearTimeout(_threadMutDebounceTimer);
        }
        _threadMutDebounceTimer = setTimeout(function() {
            _threadMutDebounceTimer = null;
            var batch = _pendingThreadMutations;
            _pendingThreadMutations = [];
            var currentCount = effectiveUnreadCount();
            jlog('[ThreadMut] batch size=' + batch.length + ' source=' + fromSource + ' count=' + currentCount);
            var bumped = tryBumpThreadMutSeq(batch, currentCount);
            if (bumped) {
                refreshActivitySnapshot();
            }
        }, THREAD_MUT_COOLDOWN_MS);
    }

    // Bump activitySeq when conversation-list or active-thread childList changes
    // while count > 0. Narrowed to childList+subtree only — avoids attribute /
    // characterData churn from presence dots, typing indicators, read receipts.
    // Debounced 400 ms so that a burst of React reconciliation mutations only
    // triggers one snapshot comparison.
    //
    // Observers installed:
    //  1. Sidebar (navigation/complementary) — existing conversation-list watcher.
    //  2. Thread area ([data-scope="messages_table"] or [role="main"]) — so that
    //     follow-up messages from the same author change the fingerprint even when
    //     the sidebar does not update.
    //  3. Body-level fallback observer — catches mutations outside thread/sidebar
    //     with pre-filter for relevant ancestors.
    //  4. Shadow DOM observer chaining — observes shadow roots under thread/body.
    //
    // Guards: we tag observed nodes with a JS property so we never install
    // multiple observers on the same node. The thread observer uses retry
    // (via setInterval) because Messenger SPA may mount the thread root later.

    var _threadObserverInstalled = false;
    var _threadObserverRetryTimer = null;
    var _bodyFallbackInstalled = false;
    var _installedShadowRoots = [];

    function _makeDebounced() {
        return function() {
            if (activityDebounceTimer !== null) {
                clearTimeout(activityDebounceTimer);
            }
            activityDebounceTimer = setTimeout(function() {
                activityDebounceTimer = null;
                refreshActivitySnapshot();
            }, 400);
        };
    }

    // ---------------------------------------------------------------------------
    // Shadow DOM observer chaining
    // Detect shadowRoot hosts under threadRoot/body and observe them with the
    // same mutation path. Avoid duplicate installs via _installedShadowRoots set.
    // ---------------------------------------------------------------------------
    function tryObserveShadowRoots(scopeEl) {
        if (!scopeEl) return;
        try {
            var all = scopeEl.querySelectorAll('*');
            for (var si3 = 0; si3 < Math.min(all.length, 300); si3++) {
                var host = all[si3];
                if (host.shadowRoot && _installedShadowRoots.indexOf(host) === -1) {
                    _installedShadowRoots.push(host);
                    var shadowObs = new MutationObserver(function(muts) {
                        _processMutationBatch(muts, 'shadow');
                    });
                    shadowObs.observe(host.shadowRoot, { childList: true, subtree: true });
                    jlog('[Activity] shadow observer installed on ' + (host.tagName || 'unknown'));
                }
            }
        } catch(_) {}
    }

    function tryInstallThreadObserver() {
        if (_threadObserverInstalled) return;
        try {
            var threadRoot = document.querySelector('[data-scope="messages_table"]')
                           || document.querySelector('[role="main"]');
            if (!threadRoot) return; // not mounted yet — retry will fire again
            if (threadRoot._mxThreadObserverInstalled) return; // already tagged
            threadRoot._mxThreadObserverInstalled = true;
            _threadObserverInstalled = true;
            if (_threadObserverRetryTimer !== null) {
                clearInterval(_threadObserverRetryTimer);
                _threadObserverRetryTimer = null;
            }
            emitThreadDiag(threadRoot);
            var threadObserver = new MutationObserver(function(mutationsList) {
                _processMutationBatch(mutationsList, 'thread');
            });
            threadObserver.observe(threadRoot, {
                childList: true,
                subtree: true
            });
            jlog('[Activity] thread observer installed on '
                + (threadRoot.getAttribute('data-scope') || threadRoot.getAttribute('role') || 'main'));
            // Also chain shadow DOM observers under the thread root.
            tryObserveShadowRoots(threadRoot);
        } catch(e) {
            jlog('[Activity] tryInstallThreadObserver failed: ' + String(e));
        }
    }

    // ---------------------------------------------------------------------------
    // Body-level fallback observer
    // Observes document.body childList+subtree with a pre-filter for relevant
    // thread/main/messages_table/presentation ancestors. Feeds the same pending
    // mutation/debounce path as the thread observer.
    // ---------------------------------------------------------------------------
    function tryInstallBodyFallbackObserver() {
        if (_bodyFallbackInstalled) return;
        if (!document.body) return;
        if (document.body._mxBodyFallbackInstalled) return;
        document.body._mxBodyFallbackInstalled = true;
        _bodyFallbackInstalled = true;
        var bodyObs = new MutationObserver(function(mutationsList) {
            var relevant = [];
            for (var i = 0; i < mutationsList.length; i++) {
                if (_isRelevantMutation(mutationsList[i])) {
                    relevant.push(mutationsList[i]);
                }
            }
            if (relevant.length > 0) {
                _processMutationBatch(relevant, 'body-fallback');
            }
        });
        bodyObs.observe(document.body, { childList: true, subtree: true });
        jlog('[Activity] body-level fallback observer installed');
        // Chain shadow DOM observers under body too.
        tryObserveShadowRoots(document.body);
    }

    function setupActivityObserver() {
        try {
            var listRoot = document.querySelector('[role="navigation"]')
                        || document.querySelector('[role="complementary"]')
                        || document.querySelector('nav')
                        || document.body;
            if (!listRoot) return;
            if (!listRoot._mxSidebarObserverInstalled) {
                listRoot._mxSidebarObserverInstalled = true;
                var convObserver = new MutationObserver(_makeDebounced());
                // childList + subtree only — no attributes/characterData.
                convObserver.observe(listRoot, {
                    childList: true,
                    subtree: true
                });
                jlog('[Activity] sidebar observer installed on '
                    + (listRoot.getAttribute('role') || listRoot.tagName));
            }
        } catch(e) {
            jlog('[Activity] Failed to set up sidebar activity observer: ' + String(e));
        }

        // Thread observer — attempt immediately, then retry every 2 s until mounted.
        tryInstallThreadObserver();
        if (!_threadObserverInstalled) {
            _threadObserverRetryTimer = setInterval(function() {
                tryInstallThreadObserver();
                // Also retry shadow root scan periodically.
                if (_threadObserverInstalled) {
                    tryObserveShadowRoots(document.querySelector('[data-scope="messages_table"]')
                        || document.querySelector('[role="main"]') || document.body);
                }
            }, 2000);
        }

        // Body-level fallback observer — always install in addition to thread observer.
        tryInstallBodyFallbackObserver();
    }

    // ---------------------------------------------------------------------------
    // Iframe postMessage bridge for __mx_thread_bump__
    // In non-top frames: when threadMutSeq bumps, post {type:'__mx_thread_bump__', seq}
    // to top. In top frame: receive and merge the seq then refreshActivitySnapshot.
    // Preserves existing __mx_notif__ bridge behavior.
    // ---------------------------------------------------------------------------
    if (window !== window.top) {
        // Non-top frame: hook threadMutSeq bumps by wrapping tryBumpThreadMutSeq.
        var _origTryBump = tryBumpThreadMutSeq;
        tryBumpThreadMutSeq = function(mutationsList, currentCount) {
            var bumped = _origTryBump(mutationsList, currentCount);
            if (bumped) {
                try {
                    window.top.postMessage({
                        type: '__mx_thread_bump__',
                        seq: threadMutSeq
                    }, '*');
                } catch(_) {}
            }
            return bumped;
        };
    }
    if (window === window.top) {
        window.addEventListener('message', function(e) {
            if (!e.data || typeof e.data !== 'object') return;
            if (e.data.type === '__mx_thread_bump__') {
                var remoteSeq = parseInt(e.data.seq, 10) || 0;
                if (remoteSeq > threadMutSeq) {
                    threadMutSeq = remoteSeq;
                    lastThreadMutSeqAt = Date.now();
                    jlog('[ThreadMut] iframe bump received seq=' + threadMutSeq + ' from=' + String(e.origin));
                    refreshActivitySnapshot();
                }
            }
        });
    }

    // ---------------------------------------------------------------------------
    // Send helpers
    // ---------------------------------------------------------------------------

    // Dispatch count + sender + activitySig to Rust immediately (used for count === 0).
    // For count=0: send activitySig="" immediately, but preserve baseline (zero-timer
    // will clean up after 7 s if zero persists, or on window focus).
    function sendUnreadCountNow(count) {
        try {
            var sender = '';
            var activitySig = '';
            if (count === 0) {
                // Send empty sig immediately, but keep baseline alive (zero-timer).
                // Focused zero: reset baseline right away (user saw messages).
                var focused = false;
                try { focused = typeof document.hasFocus === 'function' && document.hasFocus(); } catch(_) {}
                if (focused) {
                    resetActivityState();
                } else {
                    scheduleZeroReset();
                }
            } else {
                sender = getFirstUnreadSenderName();
                emitSenderHintViaTitle(count, sender);
                activitySig = buildSig(count);
            }
            jlog('[Unread] immediate count=' + count
                + ' sender=' + JSON.stringify(sender)
                + ' activitySig=' + JSON.stringify(activitySig));
            window.__TAURI__.core.invoke('update_unread_count',
                { count: count, sender: sender, activitySig: activitySig });
            if (count > 0) {
                lastSentSig = activitySig;
            }
        } catch(e) { jlog('[Unread] Failed to send unread count: ' + String(e)); }
    }

    // For count > 0, defer ~500 ms so React DOM has time to render the sender.
    // Optimistically records lastSentSig before setTimeout to prevent duplicate
    // scheduling for the same sig.  Reverts lastSentSig if the send is skipped.
    function sendUnreadCount(count) {
        if (count === 0) {
            sendUnreadCountNow(0);
            return;
        }
        // Cancel any pending zero-timer since count went positive again.
        cancelZeroTimer();
        // Refresh snapshot now (count > 0) so seq is up-to-date before we
        // build the optimistic sig.
        refreshActivitySnapshot();
        var optimisticSig = buildSig(count);
        // Optimistic update — prevents duplicate scheduling for same sig.
        var prevLastSentSig = lastSentSig;
        lastSentSig = optimisticSig;
        setTimeout(function() {
            var currentCount = effectiveUnreadCount();
            if (currentCount === 0) {
                // Count dropped — revert optimistic sig so next real event fires.
                lastSentSig = prevLastSentSig;
                jlog('[Unread] delayed send skipped (count now 0, was '
                    + count + ')');
                return;
            }
            var effectiveCount = currentCount;
            // Re-read snapshot in case more DOM settled during the 500 ms wait.
            refreshActivitySnapshot();
            var sender = getFirstUnreadSenderName();
            emitSenderHintViaTitle(effectiveCount, sender);
            var activitySig = buildSig(effectiveCount);
            // Update lastSentSig to the final sig (may differ from optimistic if
            // snapshot changed during the delay).
            lastSentSig = activitySig;
            jlog('[Unread] delayed count=' + effectiveCount
                + ' sender=' + JSON.stringify(sender)
                + ' activitySig=' + JSON.stringify(activitySig)
                + (effectiveCount !== count ? ' (count changed from ' + count + ')' : ''));
            try {
                window.__TAURI__.core.invoke('update_unread_count',
                    { count: effectiveCount, sender: sender, activitySig: activitySig });
            } catch(e) { jlog('[Unread] Failed to send unread count: ' + String(e)); }
        }, 500);
    }

    function setupObserver() {
        var lastCount = effectiveUnreadCount();
        prevTitleCount = getUnreadCountFromTitle();
        sendUnreadCount(lastCount);
        setupActivityObserver();
        var titleElement = document.querySelector('title');
        if (titleElement) {
            var observer = new MutationObserver(function() {
                var newCount = effectiveUnreadCount();
                if (newCount !== lastCount) {
                    // Track rising edge BEFORE updating lastCount.
                    markRisingEdge(newCount);
                    lastCount = newCount;
                    sendUnreadCount(newCount);
                }
            });
            observer.observe(titleElement, { childList: true, characterData: true, subtree: true });
        }
        // Polling fallback: also catches sig changes (new message, same count) and
        // read-in-place reconciliation (title keeps `(N)` until navigation, but the
        // sidebar DOM clears the unread marker — effectiveUnreadCount() picks that up).
        setInterval(function() {
            var newCount = effectiveUnreadCount();
            if (newCount > 0) {
                refreshActivitySnapshot();
            }
            var currentSig = buildSig(newCount);
            if (newCount !== lastCount || (newCount > 0 && currentSig !== lastSentSig)) {
                markRisingEdge(newCount);
                lastCount = newCount;
                sendUnreadCount(newCount);
            }
        }, 2000);

        // When the window gains focus, recompute the effective count immediately:
        //  - an in-place read performed while unfocused is reconciled to the lower
        //    DOM count without waiting for the 2 s poll, and
        //  - a count=0 result resets the activity baseline (user has seen messages).
        window.addEventListener('focus', function() {
            var fc = effectiveUnreadCount();
            if (fc !== lastCount) {
                markRisingEdge(fc);
                lastCount = fc;
                sendUnreadCount(fc);
            }
            if (fc === 0 && (lastActivitySnapshot.length > 0 || zeroTimer !== null)) {
                jlog('[Activity] window focused with count=0 — resetting baseline');
                resetActivityState();
            }
        });

        // Attribute-change observer for rapid badge clearing.
        //
        // The 2 s poll already handles in-place reads, but with up to 2 s
        // latency.  This observer fires immediately when the sidebar DOM
        // updates an aria-label or class attribute (e.g. Messenger removes the
        // bold/unread indicator from a conversation after the user reads it),
        // then re-evaluates and sends the updated count within 300 ms.
        //
        // Scoped to the sidebar root so we don't pay the cost of observing
        // all attribute mutations on the full document in a React app.
        // Falls back gracefully: if no sidebar root is found the 2 s poll still
        // provides coverage via the improved getAllThreadLinks() fallback.
        (function installUnreadClearObserver() {
            try {
                var sidebarRoot = document.querySelector('[role="navigation"]')
                    || document.querySelector('[role="complementary"]')
                    || document.querySelector('nav');
                if (!sidebarRoot) {
                    try { sidebarRoot = getConversationListRoot(); } catch(_) {}
                }
                if (!sidebarRoot) {
                    jlog('[Unread] no sidebar root for attr observer; 2s poll provides coverage');
                    return;
                }
                if (sidebarRoot._mxUnreadClearAttrObserver) return;
                sidebarRoot._mxUnreadClearAttrObserver = true;
                var attrClearTimer = null;
                var attrObs = new MutationObserver(function() {
                    if (attrClearTimer !== null) clearTimeout(attrClearTimer);
                    attrClearTimer = setTimeout(function() {
                        attrClearTimer = null;
                        var newCount = effectiveUnreadCount();
                        if (newCount !== lastCount) {
                            jlog('[Unread] attr-observer: count ' + lastCount + ' → ' + newCount);
                            markRisingEdge(newCount);
                            lastCount = newCount;
                            sendUnreadCount(newCount);
                        }
                    }, 300);
                });
                attrObs.observe(sidebarRoot, {
                    subtree: true,
                    attributes: true,
                    attributeFilter: ['aria-label', 'class']
                });
                jlog('[Unread] attr-change observer installed for rapid badge clearing');
            } catch(_) {}
        })();
    }

    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', setupObserver);
    } else {
        setupObserver();
    }
})();
"#;

/// Periodically hides Messenger "offline" / "Unable to load" dialogs so that
/// the cached content remains readable when the network is unavailable.
///
/// Injected at document-start; relies on `setInterval` to catch late dialogs.
const OFFLINE_DIALOG_HIDER_SCRIPT: &str = r#"
(function() {
    function hideOfflineDialogs() {
        var dialogs = document.querySelectorAll('[role="dialog"]');
        dialogs.forEach(function(el) {
            var text = el.textContent || '';
            if (text.includes('offline') || text.includes('Unable to load') ||
                text.includes('connection') || text.includes('internet') || text.includes('Retry')) {
                el.style.display = 'none';
                var backdrop = el.previousElementSibling;
                if (backdrop && backdrop.style) { backdrop.style.display = 'none'; }
            }
        });
    }
    setInterval(hideOfflineDialogs, 3000);
    document.addEventListener('visibilitychange', hideOfflineDialogs);
})();
"#;

/// Injects a fixed offline-mode banner and exposes
/// `window.__messenger_updateBanner(isOffline)` for Rust to call.
///
/// Injected at document-start; banner is appended to `<body>` once the DOM
/// is ready.  The `banner_text` argument is the translated banner string.
fn build_offline_banner_script(banner_text: &str) -> String {
    format!(
        r#"(function() {{
    function injectBanner() {{
        if (document.getElementById('__messenger_offline_banner__')) return;
        var banner = document.createElement('div');
        banner.id = '__messenger_offline_banner__';
        banner.style.cssText = 'display:none;position:fixed;top:0;left:0;right:0;z-index:999999;background:#f0ad4e;color:#fff;text-align:center;padding:8px 16px;font-size:13px;font-weight:500;font-family:-apple-system,BlinkMacSystemFont,Segoe UI,Roboto,sans-serif;';
        banner.textContent = '{}';
        document.body.prepend(banner);
        function updateBanner(isOffline) {{
            banner.style.display = isOffline ? 'block' : 'none';
        }}
        window.addEventListener('online',  function() {{ updateBanner(false); }});
        window.addEventListener('offline', function() {{ updateBanner(true);  }});
        if (!navigator.onLine) {{ updateBanner(true); }}
        window.__messenger_updateBanner = updateBanner;
    }}
    if (document.readyState === 'loading') {{
        document.addEventListener('DOMContentLoaded', injectBanner);
    }} else {{
        injectBanner();
    }}
}})();"#,
        banner_text
    )
}

/// Builds the injection script that renders a cached HTML snapshot for
/// offline viewing.
///
/// The snapshot is Messenger HTML captured from the remote page. Rendering it
/// with `document.write` in the local `loading.html` document would execute
/// its `<script>` tags and inline handlers with **local-origin IPC
/// privileges** — a remote page could persist a snapshot that later calls
/// every command granted by `capabilities/default.json` (`clear_all_data`,
/// `set_autostart`, …). Render it in an iframe with an empty `sandbox`
/// attribute instead: scripts, same-origin access, forms, popups and top
/// navigation are all blocked. A `<base>` tag keeps Messenger asset URLs
/// resolving instead of falling back to `tauri://localhost`.
fn build_offline_snapshot_inject(snapshot_html: &str, banner_text: &str) -> String {
    let snapshot_json = serde_json::to_string(snapshot_html).unwrap_or_else(|_| "\"\"".to_string());
    let banner_json = serde_json::to_string(banner_text).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(function(){{
    var snapshot = {snapshot};
    var base = '<base href="https://www.messenger.com/">';
    var head = /<head([^>]*)>/i.exec(snapshot);
    if (head) {{
        snapshot = snapshot.replace(head[0], head[0] + base);
    }} else {{
        snapshot = '<head>' + base + '</head>' + snapshot;
    }}
    var frame = document.createElement('iframe');
    // Empty sandbox: no scripts, no same-origin access, no forms, no popups.
    frame.setAttribute('sandbox', '');
    frame.setAttribute('referrerpolicy', 'no-referrer');
    frame.style.cssText = 'position:fixed;top:0;left:0;right:0;bottom:0;width:100%;height:100%;border:0;background:#fff;z-index:999998;';
    frame.srcdoc = snapshot;
    document.body.appendChild(frame);
    var b=document.createElement('div');
    b.id='__messenger_offline_banner__';
    b.style.cssText='display:block;position:fixed;top:0;left:0;right:0;z-index:999999;background:#f0ad4e;color:#fff;text-align:center;padding:8px 16px;font-size:13px;font-weight:500;font-family:-apple-system,BlinkMacSystemFont,Segoe UI,Roboto,sans-serif;';
    b.textContent={banner};
    if(document.body)document.body.prepend(b);
}})()"#,
        snapshot = snapshot_json,
        banner = banner_json,
    )
}

/// Builds the scrollbar fix injection script with platform-specific behaviour.
///
/// **Root cause (discovered after 6 failed CSS attempts):**
/// The coloured strip in the Messenger chat area is NOT a scrollbar at all.
/// It is the `background: linear-gradient(…)` of the chat-theme container
/// (857 × 382 px) showing through the *transparent* macOS WKWebView overlay
/// scrollbar area.  Because the overlay scrollbar floats over content without
/// its own opaque track, any container background bleeds through.
///
/// `scrollbar-color` / `accent-color` CSS had zero effect because the colour
/// was never coming from a scrollbar property to begin with.
///
/// **Fix on macOS:** `scrollbar-width: none !important` hides the native
/// overlay scrollbar entirely, eliminating the transparent strip where the
/// gradient was visible.  Messenger's own custom div-based scrollbars (left
/// chat-list panel) are unaffected — they are ordinary `<div>` elements, not
/// native scrollbars.  Trackpad / scroll-wheel navigation continues to work.
///
/// **Fix on Windows / Linux:** Custom `::-webkit-scrollbar` rules replace the
/// default scrollbar rendering with a neutral grey style.  `scrollbar-width`
/// is intentionally NOT set to none on these platforms because persistent
/// scrollbars are part of the expected UI on those OSes.
fn build_scrollbar_fix_script(is_macos: bool) -> String {
    // On macOS: hide the native overlay scrollbar so it cannot reveal the
    // gradient chat-theme background behind it.
    // On other platforms: keep the scrollbar but style it neutral grey.
    let scrollbar_width_rule = if is_macos {
        "scrollbar-width: none !important;"
    } else {
        "scrollbar-color: rgba(128,128,128,0.5) transparent !important;"
    };

    format!(
        r#"(function() {{
    var STYLE_ID = '__messengerx_scrollbar_fix__';

    function createStyle() {{
        var style = document.createElement('style');
        style.id = STYLE_ID;
        style.textContent = `
            /* MessengerX — scrollbar fix.
             *
             * macOS: scrollbar-width:none hides the transparent overlay
             *   scrollbar so the chat-theme gradient behind it is invisible.
             * Win/Linux: neutral grey scrollbar-color instead of theme accent.
             * Specificity 2,0,0 beats any Messenger class selector chain.
             */
            *:not(#__msrx__):not(#__msrx__),
            *:not(#__msrx__):not(#__msrx__)::before,
            *:not(#__msrx__):not(#__msrx__)::after {{
                {scrollbar_width_rule}
            }}

            /* Chromium-based WebViews (Windows WebView2, Linux WebKitGTK). */
            ::-webkit-scrollbar {{ width: 8px; height: 8px; }}
            ::-webkit-scrollbar-track {{ background: transparent !important; }}
            ::-webkit-scrollbar-thumb {{
                background: rgba(128, 128, 128, 0.45) !important;
                border-radius: 4px;
            }}
            ::-webkit-scrollbar-thumb:hover {{
                background: rgba(128, 128, 128, 0.65) !important;
            }}
            ::-webkit-scrollbar-corner {{ background: transparent !important; }}
        `;
        return style;
    }}

    function ensureStyleLast() {{
        var parent = document.head || document.documentElement;
        var existing = document.getElementById(STYLE_ID);
        if (existing) {{
            if (existing !== parent.lastElementChild) {{
                parent.appendChild(existing);
            }}
        }} else {{
            parent.appendChild(createStyle());
        }}
    }}

    function setup() {{
        ensureStyleLast();

        /* Re-append whenever Messenger lazily loads new stylesheets. */
        new MutationObserver(function(mutations) {{
            for (var i = 0; i < mutations.length; i++) {{
                var added = mutations[i].addedNodes;
                for (var j = 0; j < added.length; j++) {{
                    var n = added[j];
                    if (n.nodeType === 1 && n.id !== STYLE_ID) {{
                        var tag = n.tagName;
                        if (tag === 'STYLE' || tag === 'LINK') {{
                            ensureStyleLast();
                            return;
                        }}
                    }}
                }}
            }}
        }}).observe(document.head || document.documentElement, {{ childList: true }});

        /* Sync color-scheme with Messenger dark/light mode so native
         * controls (e.g. input fields) use the correct contrast. */
        function syncColorScheme() {{
            var isDark = !!document.querySelector('.__fb-dark-mode');
            document.documentElement.style.setProperty(
                'color-scheme', isDark ? 'dark' : 'light', 'important'
            );
        }}
        syncColorScheme();
        new MutationObserver(syncColorScheme).observe(
            document.body || document.documentElement,
            {{ attributes: true, subtree: true, attributeFilter: ['class'] }}
        );
    }}

    if (document.readyState === 'loading') {{
        document.addEventListener('DOMContentLoaded', setup);
    }} else {{
        setup();
    }}
}})();
"#,
        scrollbar_width_rule = scrollbar_width_rule
    )
}

/// Builds a JavaScript snippet that overrides `window.matchMedia` so that
/// `prefers-color-scheme` queries return the forced appearance mode.
///
/// The script first checks `sessionStorage['__mx_appearance']` for a runtime
/// override (set by the tray/menu appearance handler when switching themes),
/// then falls back to the baked-in `mode` string from Rust settings.  This
/// two-layer approach means:
///
/// - **Startup**: the baked-in mode applies (sessionStorage is empty).
/// - **Runtime switch**: the handler sets sessionStorage and reloads the page;
///   the init-script re-runs on the new load and picks up the sessionStorage
///   value, so the new theme takes effect without restarting the app.
/// - **App restart**: sessionStorage is cleared; the new baked-in mode
///   (rebuilt from updated Rust settings) applies.
///
/// Baked-in `mode` values: `"dark"`, `"light"`, or `"system"` (no override).
fn build_appearance_script(mode: &str) -> String {
    format!(
        r#"(function() {{
    try {{
        var _rt = sessionStorage.getItem('__mx_appearance');
        var _m = (_rt !== null) ? _rt : '{mode}';
        if (_m === 'dark' || _m === 'light') {{
            var _fd = (_m === 'dark');
            var _o = window.matchMedia.bind(window);
            window.matchMedia = function(q) {{
                if (typeof q === 'string' && q.indexOf('prefers-color-scheme') !== -1) {{
                    var _d = q.indexOf('dark') !== -1;
                    return {{
                        matches: _fd ? _d : !_d,
                        media: q,
                        onchange: null,
                        addListener: function() {{}},
                        removeListener: function() {{}},
                        addEventListener: function() {{}},
                        removeEventListener: function() {{}},
                        dispatchEvent: function() {{ return false; }}
                    }};
                }}
                return _o(q);
            }};
        }}
    }} catch(_e) {{}}
}})();"#,
        mode = mode
    )
}

/// Returns `true` when a persisted startup URL points to a concrete Messenger
/// thread that is safe to restore on next app launch.
///
/// E2EE thread URLs (`/e2ee/t/...`) are deliberately excluded — WKWebView
/// processes e2ee threads asynchronously and emits a blank title during
/// initial load, which the crash detector misinterprets as a WebKitWebProcess
/// crash → endless reload loop.
fn is_safe_messenger_startup_url(value: &str) -> bool {
    let Ok(parsed) = url::Url::parse(value) else {
        return false;
    };

    if parsed.scheme() != "https" {
        return false;
    }

    if parsed.host_str() != Some("www.messenger.com") {
        return false;
    }

    let path = parsed.path();
    path.starts_with("/t/")
}

/// Browser compatibility shims that make Messenger treat the embedded WebView
/// as a fully capable Chrome instance for audio and video calls.
///
/// **Problem 1 — `window.chrome` missing on WKWebView / WebKitGTK:**
/// We spoof a Chrome user-agent string so Messenger serves its full web-app.
/// However, on non-Chromium WebViews (macOS WKWebView, Linux WebKitGTK) the
/// `window.chrome` object that real Chrome exposes is absent.  Messenger (and
/// other React apps) detect this to decide whether to enable the WebRTC call
/// UI.  Without the stub, 1-to-1 voice/video call buttons remain disabled even
/// though the WebView supports WebRTC.
///
/// **Problem 2 — `navigator.mediaDevices` availability:**
/// Some older WebKit versions expose `navigator.mediaDevices` as `undefined`
/// (it requires a secure context AND the browser to have opted into media
/// devices support).  We expose a thin `getUserMedia` shim that delegates to
/// `webkitGetUserMedia` (still present on older WebKit) as a fallback so that
/// Messenger's capability detection does not give up prematurely.
///
/// Note: The `navigator.permissions.query` hook in `NOTIFICATION_OVERRIDE_SCRIPT`
/// already returns `'granted'` for `'microphone'` and `'camera'` — that is the
/// primary signal Messenger checks.  This script provides a second layer for
/// platforms / versions where the property existence check fires first.
///
/// Injected **at document-start** on all platforms.  WebView2 (Windows) is
/// already Chromium and has `window.chrome`, so the guard `if (!window.chrome)`
/// makes the injection a no-op there.
pub(crate) const CALL_COMPAT_SCRIPT: &str = r#"(function() {
    // Helper: forward a message to the Rust log file.
    // Retries once after 2 s in case Tauri IPC is not yet ready at document-start.
    function diag(msg) {
        function send() {
            try { window.__TAURI__.core.invoke('js_log', { message: '[CallCompat] ' + msg }).catch(function() {}); } catch(_) {}
        }
        send();
        setTimeout(send, 2000);
    }

    // -----------------------------------------------------------------------
    // 1. window.chrome stub
    //    Messenger uses `'chrome' in window` (or `!!window.chrome`) to confirm
    //    the browser is Chromium-based.  WKWebView (macOS) and WebKitGTK (Linux)
    //    do not expose this object.  Provide a minimal stub that satisfies the
    //    most common checks without breaking anything.
    //    Guard: no-op on WebView2 (Windows) where window.chrome already exists.
    // -----------------------------------------------------------------------
    try {
        if (!window.chrome) {
            window.chrome = {
                runtime: {
                    // No-op stub; Messenger may check typeof sendMessage.
                    sendMessage: function() {},
                    onMessage: { addListener: function() {}, removeListener: function() {} },
                    id: undefined
                },
                app: {
                    isInstalled: false,
                    InstallState: { DISABLED: 'disabled', INSTALLED: 'installed', NOT_INSTALLED: 'not_installed' },
                    RunningState:  { CANNOT_RUN: 'cannot_run', READY_TO_RUN: 'ready_to_run', RUNNING: 'running' }
                },
                loadTimes: function() { return {}; },
                csi: function() { return {}; }
            };
            diag('window.chrome stub installed');
        } else {
            diag('window.chrome already present (WebView2)');
        }
    } catch(e) { diag('chrome stub error: ' + e); }

    // -----------------------------------------------------------------------
    // 2. RTCPeerConnection — unprefixed alias
    //    Older WebKit versions (some WebKitGTK builds) ship RTCPeerConnection
    //    under the `webkit` prefix only.  Messenger checks `window.RTCPeerConnection`
    //    directly; if it is undefined the call feature is disabled.
    // -----------------------------------------------------------------------
    try {
        if (typeof window.RTCPeerConnection === 'undefined') {
            if (typeof window.webkitRTCPeerConnection !== 'undefined') {
                window.RTCPeerConnection  = window.webkitRTCPeerConnection;
                window.RTCIceCandidate    = window.webkitRTCIceCandidate    || window.RTCIceCandidate;
                window.RTCSessionDescription = window.webkitRTCSessionDescription || window.RTCSessionDescription;
                diag('RTCPeerConnection alias from webkitRTCPeerConnection');
            } else {
                diag('RTCPeerConnection MISSING — WebRTC likely not compiled in this WebKit build');
            }
        } else {
            diag('RTCPeerConnection present');
        }
    } catch(e) { diag('RTCPeerConnection alias error: ' + e); }

    // -----------------------------------------------------------------------
    // 3. navigator.mediaDevices shim
    //    On older WebKit, mediaDevices can be undefined even in a secure context.
    //    Provide a shim that delegates getUserMedia to the legacy
    //    navigator.getUserMedia / webkitGetUserMedia API.
    //    Guard: skip if already present.
    // -----------------------------------------------------------------------
    try {
        if (!navigator.mediaDevices) {
            Object.defineProperty(navigator, 'mediaDevices', {
                value: {
                    getUserMedia: function(constraints) {
                        var gUM = navigator.getUserMedia ||
                                  navigator.webkitGetUserMedia ||
                                  navigator.mozGetUserMedia;
                        if (!gUM) {
                            return Promise.reject(new DOMException('getUserMedia not available', 'NotSupportedError'));
                        }
                        return new Promise(function(resolve, reject) {
                            gUM.call(navigator, constraints, resolve, reject);
                        });
                    },
                    enumerateDevices: function() { return Promise.resolve([]); },
                    getSupportedConstraints: function() { return {}; }
                },
                writable: false, configurable: true
            });
            diag('navigator.mediaDevices shim installed');
        } else {
            diag('navigator.mediaDevices present');
        }
    } catch(e) { diag('mediaDevices shim error: ' + e); }

    // -----------------------------------------------------------------------
    // 4. navigator.userAgentData stub (User Agent Client Hints)
    //    Chrome exposes navigator.userAgentData with a `brands` array that
    //    includes "Google Chrome".  WKWebView (macOS) and WebKitGTK (Linux)
    //    do not expose this API even when the UA string is set to Chrome.
    //    Messenger's e2ee call UI checks for a Chrome brand entry to decide
    //    whether to enable encrypted call buttons — without it, the buttons
    //    are greyed out with "unsupported browser" in all e2ee (private) DMs.
    //    Guard: no-op on WebView2 (Windows) where the real object already
    //    exists.
    // -----------------------------------------------------------------------
    try {
        if (!navigator.userAgentData) {
            var _brands = [
                { brand: 'Chromium',      version: '136' },
                { brand: 'Google Chrome', version: '136' },
                { brand: 'Not_A Brand',   version: '24'  }
            ];
            var _uaData = {
                brands:   _brands,
                mobile:   false,
                platform: 'Windows',
                getHighEntropyValues: function() {
                    return Promise.resolve({
                        architecture:    'x86',
                        bitness:         '64',
                        brands:          _brands,
                        fullVersionList: [
                            { brand: 'Chromium',      version: '136.0.7103.113' },
                            { brand: 'Google Chrome', version: '136.0.7103.113' },
                            { brand: 'Not_A Brand',   version: '24.0.0.0' }
                        ],
                        mobile:          false,
                        model:           '',
                        platform:        'Windows',
                        platformVersion: '10.0.0',
                        uaFullVersion:   '136.0.7103.113',
                        wow64:           false
                    });
                },
                toJSON: function() {
                    return { brands: _brands, mobile: false, platform: 'Windows' };
                }
            };
            Object.defineProperty(navigator, 'userAgentData', {
                value: _uaData,
                writable: false,
                configurable: true,
                enumerable: true
            });
            diag('navigator.userAgentData stub installed');
        } else {
            diag('navigator.userAgentData already present (WebView2)');
        }
    } catch(e) { diag('userAgentData stub error: ' + e); }

    // -----------------------------------------------------------------------
    // 5. navigator.vendor + navigator.platform spoof
    //    Chrome on Windows reports:  vendor="Google Inc.", platform="Win32".
    //    WKWebView (macOS) always reports vendor="Apple Computer, Inc." and
    //    platform="MacIntel" regardless of the spoofed UA string.
    //    Messenger checks both as secondary browser fingerprints — a mismatch
    //    causes Chrome detection to fail even when UA + window.chrome +
    //    navigator.userAgentData are all correct.
    //    Guard: no-op if the vendor already looks like Google (WebView2/Win).
    // -----------------------------------------------------------------------
    try {
        if (navigator.vendor && navigator.vendor.indexOf('Apple') !== -1) {
            Object.defineProperty(navigator, 'vendor', {
                get: function() { return 'Google Inc.'; },
                configurable: true
            });
            diag('navigator.vendor spoofed to Google Inc.');
        } else {
            diag('navigator.vendor: ' + navigator.vendor);
        }
    } catch(e) { diag('vendor spoof error: ' + e); }

    try {
        if (navigator.platform && navigator.platform !== 'Win32') {
            Object.defineProperty(navigator, 'platform', {
                get: function() { return 'Win32'; },
                configurable: true
            });
            diag('navigator.platform spoofed to Win32');
        } else {
            diag('navigator.platform: ' + navigator.platform);
        }
    } catch(e) { diag('platform spoof error: ' + e); }

    // -----------------------------------------------------------------------
    // 5b. RTCRtpSender / RTCRtpReceiver.prototype.createEncodedStreams stub
    //    The old Chrome Insertable Streams API (pre-W3C) exposed:
    //      sender.createEncodedStreams() → { readable, writable }
    //    WKWebView does NOT have this method but DOES implement the newer W3C
    //    transform property (hasRtpTransform=true in diagnostics).  Messenger
    //    may check `typeof createEncodedStreams === 'function'` before deciding
    //    to use e2ee encoding.  Installing a stub that returns a TransformStream
    //    pair passes that check; the actual e2ee encoding path will use the W3C
    //    RTCRtpScriptTransform API (available as .transform on WKWebView).
    //    Guard: no-op if already present (WebView2 / real Chrome have it natively).
    // -----------------------------------------------------------------------
    try {
        if (typeof RTCRtpSender !== 'undefined' &&
                typeof RTCRtpSender.prototype.createEncodedStreams !== 'function') {
            RTCRtpSender.prototype.createEncodedStreams = function() {
                var ts = new TransformStream();
                return { readable: ts.readable, writable: ts.writable };
            };
            diag('RTCRtpSender.prototype.createEncodedStreams stub installed');
        } else if (typeof RTCRtpSender !== 'undefined') {
            diag('RTCRtpSender.prototype.createEncodedStreams already present');
        } else {
            diag('RTCRtpSender MISSING');
        }
    } catch(e) { diag('createEncodedStreams sender stub error: ' + e); }

    try {
        if (typeof RTCRtpReceiver !== 'undefined' &&
                typeof RTCRtpReceiver.prototype.createEncodedStreams !== 'function') {
            RTCRtpReceiver.prototype.createEncodedStreams = function() {
                var ts = new TransformStream();
                return { readable: ts.readable, writable: ts.writable };
            };
            diag('RTCRtpReceiver.prototype.createEncodedStreams stub installed');
        } else if (typeof RTCRtpReceiver !== 'undefined') {
            diag('RTCRtpReceiver.prototype.createEncodedStreams already present');
        } else {
            diag('RTCRtpReceiver MISSING');
        }
    } catch(e) { diag('createEncodedStreams receiver stub error: ' + e); }

    // -----------------------------------------------------------------------
    // 6. Diagnostic snapshot — logged once IPC is ready (100 ms delay covers
    //    the document-start → first tick window).
    // -----------------------------------------------------------------------
    setTimeout(function() {
        try {
            var snap = {
                ua:          navigator.userAgent.substring(0, 120),
                hasChrome:   ('chrome' in window),
                hasWebkit:   ('webkit' in window),
                webkitMH:    !!(window.webkit && window.webkit.messageHandlers),
                hasRTC:      (typeof window.RTCPeerConnection),
                hasMediaDevices: !!(navigator.mediaDevices),
                hasGUM:      !!(navigator.mediaDevices && navigator.mediaDevices.getUserMedia),
                hasUAData:   !!(navigator.userAgentData),
                uaBrands:    navigator.userAgentData
                                 ? navigator.userAgentData.brands.map(function(b){return b.brand+'/'+b.version;}).join(',')
                                 : 'none',
                navVendor:   navigator.vendor,
                navPlatform: navigator.platform,
                hasEncodedStreams: typeof RTCRtpSender !== 'undefined' && typeof RTCRtpSender.prototype.createEncodedStreams === 'function',
                hasRtpTransform:  typeof RTCRtpSender !== 'undefined' && 'transform' in RTCRtpSender.prototype,
                secureCxt:   (typeof window.isSecureContext !== 'undefined' ? window.isSecureContext : 'n/a'),
                hasCryptoSubtle: !!(window.crypto && window.crypto.subtle)
            };
            diag('snapshot ' + JSON.stringify(snap));
        } catch(e) { diag('snapshot error: ' + e); }
    }, 100);
})();
"#;

/// Force-enables call/video buttons that Messenger renders as
/// `aria-disabled="true"` when it believes the browser does not support
/// calls.  Our `CALL_COMPAT_SCRIPT` installs all required stubs before
/// React mounts, so Messenger's capability checks should pass natively.
/// This script is a second layer of defence: if a button is still
/// rendered as disabled (e.g. because of a timing gap or an un-stubbed
/// check), a `MutationObserver` immediately re-enables it.
///
/// Matches buttons whose `aria-label` / `title` / `data-tooltip` contains
/// call/video keywords in Czech, English and several other locales.
///
/// Injected **at document-start** into both the main window and all call
/// popup windows.
pub(crate) const CALL_BUTTON_UNLOCK_SCRIPT: &str = r#"(function() {
    var CALL_KEYS = [
        // Czech
        'hovor','vol\u00e1n\u00ed','video',
        // English
        'call','audio','voice',
        // German / French / Spanish / Italian / Portuguese / Polish
        'anruf','appel','llamada','chiamata','chamada','po\u0142\u0105czenie',
        // Generic fallbacks
        'phone','mic','microphone','camera'
    ];

    function matchesCall(el) {
        var t = (
            el.getAttribute('aria-label') ||
            el.getAttribute('title') ||
            el.getAttribute('data-tooltip') ||
            el.getAttribute('data-testid') || ''
        ).toLowerCase();
        for (var i = 0; i < CALL_KEYS.length; i++) {
            if (t.indexOf(CALL_KEYS[i]) !== -1) return true;
        }
        return false;
    }

    function unlock(el) {
        if (el.getAttribute('aria-disabled') !== 'true' && !el.disabled) return;
        el.setAttribute('aria-disabled', 'false');
        el.removeAttribute('disabled');
        if (el.getAttribute('tabindex') === '-1') el.setAttribute('tabindex', '0');
        el.style.pointerEvents = 'auto';
        el.style.cursor = 'pointer';
        try {
            window.__TAURI__.core.invoke('js_log', {
                message: '[CallUnlock] unlocked: ' + (el.getAttribute('aria-label') || el.tagName)
            }).catch(function() {});
        } catch(_) {}
    }

    function scan() {
        var sel = '[role="button"][aria-disabled="true"], button[disabled], button[aria-disabled="true"]';
        document.querySelectorAll(sel).forEach(function(el) {
            if (matchesCall(el)) unlock(el);
        });
    }

    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', scan);
    } else {
        scan();
    }

    function startObs() {
        if (!document.body) { setTimeout(startObs, 50); return; }
        new MutationObserver(function(muts) {
            for (var i = 0; i < muts.length; i++) {
                var m = muts[i];
                if (m.type === 'childList' && m.addedNodes.length > 0) { scan(); return; }
                if (m.type === 'attributes' && m.attributeName === 'aria-disabled') {
                    if (matchesCall(m.target)) unlock(m.target);
                    return;
                }
            }
        }).observe(document.body, {
            childList: true, subtree: true,
            attributes: true, attributeFilter: ['aria-disabled', 'disabled']
        });
    }
    startObs();
})();
"#;

/// Enriches external links in rendered messages when Messenger has no rich
/// preview (E2EE XMA fallback domain-only attachment or plain text links).
///
/// The script only observes `[role="article"]` message nodes, waits briefly
/// for native previews to settle, invokes the Rust `fetch_link_preview`
/// command (which bypasses browser CORS with strict SSRF limits), and injects
/// a clickable card. All network-supplied strings are inserted with
/// textContent/setAttribute — never innerHTML.
const LINK_PREVIEW_SCRIPT: &str = r#"(function() {
    var SELECTOR_ARTICLE = '[role="article"]';
    var SELECTOR_CARD = '[data-mx-link-preview]';
    var SELECTOR_ATTACHMENT = 'a[href][aria-label]';
    // Messenger's "Open attachment, …" aria-label is localized. Keep common
    // locales here so fallback detection and native-rich detection stay in sync.
    var ATTACHMENT_LABEL_PREFIXES = [
        'open attachment',
        'otevřít přílohu', 'otvoriť prílohu', 'otwórz załącznik',
        'anhang öffnen', 'ouvrir la pièce jointe', 'ouvrir la pièce',
        'abrir archivo adjunto', 'abrir adjunto', 'apri allegato', 'abrir anexo',
        'bijlage openen',
        'открыть вложение', 'відкрити вкладення', 'отвори прилог', 'отваряне на прикачения файл',
        'eki aç', 'ek dosyayı aç',
        '添付ファイルを開く', '첨부 파일 열기', '打开附件', '開啟附件', '開啟附加檔案',
        'فتح المرفق', 'باز کردن پیوست', 'منسلکہ کھولیں', 'संलग्नक खोलें', 'अटैचमेंट खोलें', 'সংযুক্তি খুলুন',
        'öppna bilaga', 'åbn vedhæftning', 'åpne vedlegg', 'avaa liite',
        'opna viðhengi', 'ava manus', 'atvērt pielikumu', 'atidaryti priedą', 'odpri prilogo',
        'melléklet megnyitása', 'deschide atașamentul', 'άνοιγμα συνημμένου',
        'פתיחת קובץ מצורף', 'เปิดไฟล์แนบ', 'mở tệp đính kèm', 'buka lampiran',
        'buksan ang attachment', 'fungua kiambatisho', 'agor atodiad', 'obre el fitxer adjunt'
    ];
    var MAX_PREVIEWS_PER_MESSAGE = 3;
    var SETTLE_MS = 1000;
    var FAIL_TTL_MS = 5 * 60 * 1000;
    var TRANSIENT_FAIL_TTL_MS = 15 * 1000;
    var SUCCESS_TTL_MS = 30 * 60 * 1000;
    var MAX_CACHE_ENTRIES = 200;
    var MAX_CACHE_CHARS = 8 * 1024 * 1024;
    var MAX_FAILURE_ENTRIES = 1000;
    var SCAN_DEBOUNCE_MS = 600;
    var INTERNAL_HOSTS = [
        'messenger.com', 'facebook.com', 'fbcdn.net', 'fbsbx.com',
        'fb.com', 'meta.com', 'instagram.com'
    ];
    var previewCache = new Map();
    var cacheChars = 0;
    var inflight = new Map();
    var articleSettled = new WeakMap();
    var articlePending = new WeakMap();
    var articleAttempted = new WeakMap();
    var failureUntil = new Map();
    var scanTimer = null;
    var scanTimerAt = 0;
    var initialScanLogged = false;
    var startupEnabled = window.__mxLinkPreviewsInitialEnabled !== false;
    // Start paused until the authoritative Rust setting answers, so stale
    // build-time values or wrong-origin storage cannot enable fetches.
    var previewsEnabled = false;
    var settingsSynced = false;

    function log(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[LinkPreview] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    function safeHost(url) {
        try { return new URL(url).hostname; } catch(_) { return '?'; }
    }

    function isInternalHost(host) {
        var h = String(host || '').toLowerCase();
        for (var i = 0; i < INTERNAL_HOSTS.length; i++) {
            var d = INTERNAL_HOSTS[i];
            if (h === d || h.slice(-(d.length + 1)) === '.' + d) return true;
        }
        return false;
    }

    function resolveExternalUrl(href, base) {
        if (!href) return null;
        var parsed;
        try { parsed = new URL(href, base || location.href); } catch(_) { return null; }
        if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null;
        var host = parsed.hostname.toLowerCase();
        if ((host === 'l.facebook.com' || host === 'l.messenger.com') && parsed.pathname === '/l.php') {
            var real = parsed.searchParams.get('u');
            if (!real) return null;
            try { parsed = new URL(real); } catch(_) { return null; }
            if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null;
            host = parsed.hostname.toLowerCase();
        }
        if (isInternalHost(host)) return null;
        return parsed;
    }

    function isAttachmentAnchor(anchor) {
        var label = String(anchor.getAttribute('aria-label') || '').trim().toLowerCase();
        if (!label) return false;
        for (var i = 0; i < ATTACHMENT_LABEL_PREFIXES.length; i++) {
            if (label.indexOf(ATTACHMENT_LABEL_PREFIXES[i]) === 0) return true;
        }
        return false;
    }

    function isFallbackAttachment(anchor, urlStr) {
        if (!anchor) return false;
        if (anchor.querySelector('img, video')) return false;
        var anchorUrl = resolveExternalUrl(anchor.getAttribute('href') || '');
        if (!anchorUrl || anchorUrl.href !== urlStr) return false;
        var text = String(anchor.textContent || '')
            .replace(/\s+/g, ' ').trim().toLowerCase();
        if (!text) return true;
        var host = safeHost(urlStr).toLowerCase();
        var bare = host.replace(/^www\./, '');
        var candidates = [
            host, bare, 'www.' + bare, urlStr.toLowerCase(),
            urlStr.replace(/^https?:\/\//i, '').replace(/\/$/, '').toLowerCase()
        ];
        return candidates.indexOf(text) >= 0;
    }

    function findAttachment(article, urlStr) {
        var anchors = article.querySelectorAll(SELECTOR_ATTACHMENT);
        for (var i = 0; i < anchors.length; i++) {
            var a = anchors[i];
            if (a.closest(SELECTOR_CARD) || !isAttachmentAnchor(a)) continue;
            var u = resolveExternalUrl(a.getAttribute('href') || '');
            if (u && u.href === urlStr) return a;
        }
        return null;
    }

    function findFallbackAttachments(article, urlStr) {
        var out = [];
        var anchors = article.querySelectorAll(SELECTOR_ATTACHMENT);
        for (var i = 0; i < anchors.length; i++) {
            var a = anchors[i];
            if (a.closest(SELECTOR_CARD) || !isAttachmentAnchor(a)) continue;
            var u = resolveExternalUrl(a.getAttribute('href') || '');
            if (u && u.href === urlStr && isFallbackAttachment(a, urlStr)) out.push(a);
        }
        return out;
    }

    function hasNativeRichPreview(article, urlStr) {
        var anchors = article.querySelectorAll(SELECTOR_ATTACHMENT);
        for (var i = 0; i < anchors.length; i++) {
            var a = anchors[i];
            if (a.closest(SELECTOR_CARD) || !isAttachmentAnchor(a)) continue;
            var u = resolveExternalUrl(a.getAttribute('href') || '');
            if (u && u.href === urlStr && !isFallbackAttachment(a, urlStr)) return true;
        }
        return false;
    }

    function findHiddenAttachments(article, urlStr) {
        var out = [];
        // Restoration must not depend on the localized aria-label still
        // matching: the script owns this marker, so match any anchor we hid.
        var anchors = article.querySelectorAll('a[href]');
        for (var i = 0; i < anchors.length; i++) {
            var a = anchors[i];
            if (a.closest(SELECTOR_CARD)) continue;
            if (a.getAttribute('data-mx-lp-hidden') !== '1') continue;
            var u = resolveExternalUrl(a.getAttribute('href') || '');
            if (u && u.href === urlStr) out.push(a);
        }
        return out;
    }

    function findPlainLinks(article, urlStr) {
        var out = [];
        var links = article.querySelectorAll('a[href]');
        for (var i = 0; i < links.length; i++) {
            var a = links[i];
            if (a.closest(SELECTOR_CARD) || isAttachmentAnchor(a)) continue;
            var u = resolveExternalUrl(a.getAttribute('href') || '');
            if (u && u.href === urlStr) out.push(a);
        }
        return out;
    }

    function hasCard(article, urlStr) {
        var cards = article.querySelectorAll(SELECTOR_CARD);
        for (var i = 0; i < cards.length; i++) {
            if (cards[i].getAttribute('data-mx-link-preview') === urlStr) return true;
        }
        return false;
    }

    function removeCardsFor(article, urlStr) {
        var cards = article.querySelectorAll(SELECTOR_CARD);
        for (var i = 0; i < cards.length; i++) {
            var card = cards[i];
            if (card.getAttribute('data-mx-link-preview') === urlStr && card.parentElement) {
                card.parentElement.removeChild(card);
            }
        }
    }

    function removeStaleCards(article, candidates) {
        var cards = article.querySelectorAll(SELECTOR_CARD);
        for (var i = 0; i < cards.length; i++) {
            var card = cards[i];
            var cardUrl = card.getAttribute('data-mx-link-preview') || '';
            if (!cardUrl || !Object.prototype.hasOwnProperty.call(candidates, cardUrl)) {
                if (card.parentElement) card.parentElement.removeChild(card);
            }
        }
    }

    function restoreHiddenFallbacks(article, urlStr) {
        var hiddenAnchors = findHiddenAttachments(article, urlStr);
        for (var i = 0; i < hiddenAnchors.length; i++) restoreFallback(hiddenAnchors[i]);
    }

    function restoreInvalidHiddenAttachments(article) {
        var hidden = article.querySelectorAll('[data-mx-lp-hidden="1"]');
        for (var i = 0; i < hidden.length; i++) {
            var a = hidden[i];
            if (a.closest(SELECTOR_CARD)) continue;
            var u = resolveExternalUrl(a.getAttribute('href') || '');
            if (!u || !isAttachmentAnchor(a)) restoreFallback(a);
        }
    }

    function hideFallback(fallback) {
        if (!fallback) return;
        fallback.style.display = 'none';
        if (fallback.getAttribute('data-mx-lp-hidden') !== '1') {
            fallback.setAttribute('data-mx-lp-hidden', '1');
        }
    }

    function restoreFallback(fallback) {
        if (!fallback) return;
        fallback.removeAttribute('data-mx-lp-hidden');
        fallback.style.display = '';
    }

    function findBubble(article, target) {
        var el = target.parentElement;
        while (el && el !== article) {
            try {
                var cs = getComputedStyle(el);
                var bg = cs.backgroundColor || '';
                var hasBg = bg && bg !== 'transparent' && !/rgba\(0, 0, 0, 0\)/.test(bg);
                var radius = parseFloat(cs.borderTopLeftRadius) || 0;
                if (hasBg || radius > 0) return el;
            } catch(_) {}
            el = el.parentElement;
        }
        return target.parentElement || article;
    }

    function ensureStyle() {
        if (document.getElementById('mx-link-preview-style')) return;
        var style = document.createElement('style');
        style.id = 'mx-link-preview-style';
        style.textContent = [
            '[data-mx-lp-hidden="1"]{display:none!important;}',
            '.mx-link-preview{display:flex!important;gap:10px;align-items:stretch;margin-top:8px;padding:8px;border-radius:10px;background:rgba(0,0,0,.06);color:#1c1e21;text-decoration:none;max-width:100%;box-sizing:border-box;overflow:hidden;font-family:inherit;}',
            '.mx-link-preview:hover{background:rgba(0,0,0,.10);}',
            '.mx-link-preview__img{width:96px;height:72px;object-fit:cover;border-radius:6px;flex:0 0 auto;background:rgba(0,0,0,.08);}',
            '.mx-link-preview__body{min-width:0;display:flex;flex-direction:column;justify-content:center;gap:2px;}',
            '.mx-link-preview__title{font-size:13px;font-weight:600;line-height:1.25;overflow:hidden;display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;word-break:break-word;}',
            '.mx-link-preview__domain,.mx-link-preview__desc{color:rgba(28,30,33,.62);}',
            '.mx-link-preview__domain{font-size:11px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;}',
            '.mx-link-preview__desc{font-size:12px;line-height:1.25;overflow:hidden;display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;}',
            '.__fb-dark-mode .mx-link-preview{background:rgba(255,255,255,.10);color:#f0f2f5;}',
            '.__fb-dark-mode .mx-link-preview:hover{background:rgba(255,255,255,.16);}',
            '.__fb-dark-mode .mx-link-preview__img{background:rgba(255,255,255,.10);}',
            '.__fb-dark-mode .mx-link-preview__domain,.__fb-dark-mode .mx-link-preview__desc{color:rgba(240,242,245,.72);}'
        ].join('');
        (document.head || document.documentElement).appendChild(style);
    }

    function openCardExternalFallback(urlStr) {
        try {
            var invoke = window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke;
            if (typeof invoke === 'function') {
                var pending = invoke('open_external', { url: urlStr });
                if (pending && typeof pending.catch === 'function') {
                    pending.catch(function() {
                        try {
                            window.location.assign(
                                'https://l.facebook.com/l.php?u=' + encodeURIComponent(urlStr)
                            );
                        } catch(_) {}
                    });
                    return;
                }
            }
        } catch(_) {}
        try {
            window.location.assign(
                'https://l.facebook.com/l.php?u=' + encodeURIComponent(urlStr)
            );
        } catch(_) {}
    }

    function createCard(preview, urlStr) {
        ensureStyle();
        var link = document.createElement('a');
        link.className = 'mx-link-preview';
        link.href = preview.url;
        link.target = '_blank';
        link.rel = 'noreferrer noopener nofollow';
        link.setAttribute('data-mx-link-preview', urlStr);
        var displayHost = safeHost(preview.url).replace(/^www\./, '');
        link.setAttribute('aria-label', 'Link preview: ' + (preview.title || displayHost) + ' (' + displayHost + ')');
        link.addEventListener('click', function(e) {
            e.preventDefault();
            e.stopPropagation();
            var dest = link.href;
            try {
                var parsed = new URL(dest);
                if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return;
            } catch(_) { return; }
            if (typeof window.__mxOpenExternal === 'function') {
                window.__mxOpenExternal(dest);
            } else {
                openCardExternalFallback(dest);
            }
        });
        if (preview.imageDataUrl && /^data:image\/(jpeg|png|webp);base64,/i.test(preview.imageDataUrl)) {
            var img = document.createElement('img');
            img.className = 'mx-link-preview__img';
            img.src = preview.imageDataUrl;
            img.alt = '';
            img.loading = 'lazy';
            img.referrerPolicy = 'no-referrer';
            link.appendChild(img);
        }
        var body = document.createElement('span');
        body.className = 'mx-link-preview__body';
        var title = document.createElement('span');
        title.className = 'mx-link-preview__title';
        title.textContent = preview.title || displayHost;
        body.appendChild(title);
        var domain = document.createElement('span');
        domain.className = 'mx-link-preview__domain';
        var siteName = String(preview.siteName || '').trim().replace(/^www\./i, '');
        domain.textContent = siteName && siteName.toLowerCase() !== displayHost.toLowerCase()
            ? displayHost + ' · ' + siteName
            : displayHost;
        body.appendChild(domain);
        if (preview.description) {
            var desc = document.createElement('span');
            desc.className = 'mx-link-preview__desc';
            desc.textContent = preview.description;
            body.appendChild(desc);
        }
        link.appendChild(body);
        return link;
    }

    function injectPreview(article, urlStr, preview) {
        if (!article.isConnected || hasCard(article, urlStr)) return;
        if (article.querySelectorAll(SELECTOR_CARD).length >= MAX_PREVIEWS_PER_MESSAGE) return;
        if (hasNativeRichPreview(article, urlStr)) return;
        var fallbacks = findFallbackAttachments(article, urlStr);
        var plainLinks = findPlainLinks(article, urlStr);
        var fallback = fallbacks.length > 0 ? fallbacks[0] : null;
        if (!fallback && plainLinks.length === 0) return;
        var card = createCard(preview, urlStr);
        if (fallback && fallback.parentElement) {
            fallback.parentElement.insertBefore(card, fallback);
            hideFallback(fallback);
        } else {
            var anchor = fallback || plainLinks[0];
            var bubble = findBubble(article, anchor);
            bubble.appendChild(card);
        }
        log('card injected host=' + safeHost(urlStr) + ' provider=' + (preview.provider || '?'));
    }

    function cacheEntrySize(entry) {
        if (entry.status === 'loaded' && entry.preview) {
            var p = entry.preview;
            return 256 + String(p.url || '').length + String(p.title || '').length
                + String(p.description || '').length + String(p.siteName || '').length
                + String(p.imageDataUrl || '').length + String(p.provider || '').length;
        }
        return 128;
    }

    function cacheDelete(url) {
        var entry = previewCache.get(url);
        if (!entry) return;
        cacheChars -= entry.chars || 0;
        if (cacheChars < 0) cacheChars = 0;
        previewCache.delete(url);
    }

    function recordFailureDeadline(url, until) {
        failureUntil.delete(url);
        failureUntil.set(url, until);
        if (failureUntil.size > MAX_FAILURE_ENTRIES) {
            var now = Date.now();
            failureUntil.forEach(function(value, key) {
                if (now >= value) failureUntil.delete(key);
            });
            while (failureUntil.size > MAX_FAILURE_ENTRIES) {
                var firstKey = failureUntil.keys().next().value;
                if (firstKey === undefined) break;
                failureUntil.delete(firstKey);
            }
        }
    }

    function failureDeadlineActive(url) {
        var until = failureUntil.get(url);
        if (until === undefined) return false;
        if (Date.now() >= until) {
            failureUntil.delete(url);
            return false;
        }
        return true;
    }

    function cacheSet(url, entry) {
        var now = Date.now();
        previewCache.forEach(function(existing, key) {
            if (!existing) return;
            var expired =
                (existing.status === 'loaded' && now - existing.at > SUCCESS_TTL_MS) ||
                (existing.status === 'failed' && now > existing.until);
            if (expired) cacheDelete(key);
        });
        if (previewCache.has(url)) cacheDelete(url);
        entry.chars = cacheEntrySize(entry);
        while (
            previewCache.size > 0 &&
            (previewCache.size >= MAX_CACHE_ENTRIES || cacheChars + entry.chars > MAX_CACHE_CHARS)
        ) {
            var first = previewCache.keys().next().value;
            if (first === undefined) break;
            cacheDelete(first);
        }
        previewCache.set(url, entry);
        cacheChars += entry.chars;
    }

    function cachedPreview(url) {
        var entry = previewCache.get(url);
        if (!entry) return undefined;
        if (entry.status === 'loaded') {
            if (Date.now() - entry.at > SUCCESS_TTL_MS) {
                cacheDelete(url);
                return undefined;
            }
            previewCache.delete(url);
            previewCache.set(url, entry);
            return entry.preview;
        }
        if (entry.status === 'failed') {
            if (Date.now() > entry.until) {
                cacheDelete(url);
                return undefined;
            }
            previewCache.delete(url);
            previewCache.set(url, entry);
            return null;
        }
        return undefined;
    }

    function fetchPreview(url) {
        if (!previewsEnabled) return Promise.resolve(null);
        var cached = cachedPreview(url);
        if (cached !== undefined) return Promise.resolve(cached);
        if (inflight.has(url)) return inflight.get(url);
        var invoke = window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke;
        if (typeof invoke !== 'function') {
            cacheSet(url, { status: 'failed', until: Date.now() + FAIL_TTL_MS });
            log('failed host=' + safeHost(url) + ' reason=no-ipc');
            return Promise.resolve(null);
        }
        var started = Date.now();
        var raw;
        try {
            raw = invoke('fetch_link_preview', { url: url });
        } catch(err) {
            cacheSet(url, { status: 'failed', until: Date.now() + FAIL_TTL_MS });
            log('failed host=' + safeHost(url) + ' reason=' + String(err).slice(0, 80));
            return Promise.resolve(null);
        }
        if (!raw || typeof raw.then !== 'function') {
            cacheSet(url, { status: 'failed', until: Date.now() + FAIL_TTL_MS });
            log('failed host=' + safeHost(url) + ' reason=non-promise');
            return Promise.resolve(null);
        }
        var pending = raw.then(function(res) {
            if (!res || !res.title || res.provider === 'fallback') throw new Error('empty preview');
            var preview = {
                url: res.url || url,
                title: String(res.title),
                description: res.description ? String(res.description) : '',
                siteName: res.siteName ? String(res.siteName) : '',
                imageDataUrl: res.imageDataUrl ? String(res.imageDataUrl) : '',
                provider: res.provider ? String(res.provider) : ''
            };
            cacheSet(url, { status: 'loaded', preview: preview, at: Date.now() });
            failureUntil.delete(url);
            log('loaded host=' + safeHost(url) + ' provider=' + preview.provider + ' ms=' + (Date.now() - started) + ' img=' + (preview.imageDataUrl ? 1 : 0));
            return preview;
        }).catch(function(err) {
            var reason = String(err);
            if (reason.indexOf('link previews disabled') >= 0) {
                log('skipped host=' + safeHost(url) + ' reason=disabled');
                setLinkPreviewsEnabled(false);
                return null;
            }
            var transient = reason.indexOf('timeout') >= 0
                || reason.indexOf('timed out') >= 0 || reason.indexOf('queue') >= 0;
            var until = Date.now() + (transient ? TRANSIENT_FAIL_TTL_MS : FAIL_TTL_MS);
            cacheSet(url, { status: 'failed', until: until });
            recordFailureDeadline(url, until);
            log('failed host=' + safeHost(url) + ' reason=' + reason.slice(0, 80));
            return null;
        }).then(function(res) {
            inflight.delete(url);
            scheduleScan(0);
            return res;
        });
        inflight.set(url, pending);
        return pending;
    }

    function articleSettleMap(article) {
        var map = articleSettled.get(article);
        if (!map) {
            map = Object.create(null);
            articleSettled.set(article, map);
        }
        return map;
    }

    function articlePendingSet(article) {
        var set = articlePending.get(article);
        if (!set) {
            set = new Set();
            articlePending.set(article, set);
        }
        return set;
    }

    function articleAttemptedSet(article) {
        var set = articleAttempted.get(article);
        if (!set) {
            set = new Set();
            articleAttempted.set(article, set);
        }
        return set;
    }

    function scanArticle(article) {
        if (!previewsEnabled || !article || article.nodeType !== 1 || !article.isConnected) return;
        var now = Date.now();
        var settleMap = articleSettleMap(article);
        var pendingSet = articlePendingSet(article);
        var attemptedSet = articleAttemptedSet(article);
        var candidates = Object.create(null);
        var anchors = article.querySelectorAll('a[href]');
        for (var i = 0; i < anchors.length; i++) {
            var a = anchors[i];
            if (a.closest(SELECTOR_CARD) || isAttachmentAnchor(a)) continue;
            var u = resolveExternalUrl(a.getAttribute('href') || '');
            if (u) candidates[u.href] = true;
        }
        var atts = article.querySelectorAll(SELECTOR_ATTACHMENT);
        for (var j = 0; j < atts.length; j++) {
            var att = atts[j];
            if (att.closest(SELECTOR_CARD) || !isAttachmentAnchor(att)) continue;
            var au = resolveExternalUrl(att.getAttribute('href') || '');
            if (au) candidates[au.href] = true;
        }
        attemptedSet.forEach(function(attemptedUrl) {
            if (!Object.prototype.hasOwnProperty.call(candidates, attemptedUrl)) {
                attemptedSet.delete(attemptedUrl);
            }
        });
        removeStaleCards(article, candidates);
        restoreInvalidHiddenAttachments(article);
        var waitMin = 0;
        function noteWait(ms) {
            var clamped = Math.max(50, Math.min(1100, ms));
            if (waitMin === 0 || clamped < waitMin) waitMin = clamped;
        }
        Object.keys(candidates).forEach(function(url) {
            if (hasNativeRichPreview(article, url)) {
                removeCardsFor(article, url);
                var hiddenAnchors = findHiddenAttachments(article, url);
                for (var d = 0; d < hiddenAnchors.length; d++) {
                    if (!isFallbackAttachment(hiddenAnchors[d], url)) restoreFallback(hiddenAnchors[d]);
                }
                var fallbackAnchors = findFallbackAttachments(article, url);
                for (var f = 0; f < fallbackAnchors.length; f++) {
                    if (fallbackAnchors[f].getAttribute('data-mx-lp-hidden') === '1') hideFallback(fallbackAnchors[f]);
                }
                return;
            }
            if (hasCard(article, url)) {
                var fallbackAnchors = findFallbackAttachments(article, url);
                for (var h = 0; h < fallbackAnchors.length; h++) hideFallback(fallbackAnchors[h]);
                return;
            }
            // Neither a card nor a native rich preview remains for this URL:
            // restore any anchor hidden for a now-gone card before waiting or
            // retrying, so a failed refetch never leaves the original hidden.
            restoreHiddenFallbacks(article, url);
            var att = findAttachment(article, url);
            if (att && !isFallbackAttachment(att, url)) return;
            var links = findPlainLinks(article, url);
            if (!att && links.length === 0) return;
            var firstSeen = settleMap[url];
            if (firstSeen === undefined) {
                settleMap[url] = now;
                noteWait(SETTLE_MS + 50);
                return;
            }
            var elapsed = now - firstSeen;
            if (elapsed < SETTLE_MS) {
                noteWait(SETTLE_MS - elapsed + 20);
                return;
            }
            if (pendingSet.has(url)) return;
            var cached = cachedPreview(url);
            if (cached === null) return;
            var cardCount = article.querySelectorAll(SELECTOR_CARD).length;
            var slots = MAX_PREVIEWS_PER_MESSAGE - cardCount - pendingSet.size;
            if (slots <= 0) return;
            if (cached && typeof cached === 'object') {
                injectPreview(article, url, cached);
                return;
            }
            if (failureDeadlineActive(url)) return;
            if (attemptedSet.has(url)) return;
            if (attemptedSet.size >= MAX_PREVIEWS_PER_MESSAGE) return;
            attemptedSet.add(url);
            pendingSet.add(url);
            var settle = function() {
                pendingSet.delete(url);
                scheduleScan(0);
            };
            fetchPreview(url).then(function(preview) {
                try {
                    if (preview && previewsEnabled && article.isConnected) {
                        injectPreview(article, url, preview);
                    }
                } catch(_) {
                    log('inject error host=' + safeHost(url));
                } finally {
                    settle();
                }
            }, settle);
        });
        if (waitMin > 0) scheduleScan(waitMin);
    }

    function scanAll() {
        scanTimer = null;
        scanTimerAt = 0;
        if (!previewsEnabled) return;
        try {
            var articles = document.querySelectorAll(SELECTOR_ARTICLE);
            for (var i = 0; i < articles.length; i++) scanArticle(articles[i]);
            if (!initialScanLogged && articles.length > 0) {
                initialScanLogged = true;
                log('initial scan articles=' + articles.length);
            }
        } catch(e) {
            log('scan error ' + String(e).slice(0, 120));
        }
    }

    function scheduleScan(delay) {
        if (!previewsEnabled) return;
        var ms = typeof delay === 'number' && delay >= 0 ? delay : SCAN_DEBOUNCE_MS;
        var due = Date.now() + ms;
        if (scanTimer !== null) {
            if (scanTimerAt <= due) return;
            clearTimeout(scanTimer);
            scanTimer = null;
        }
        scanTimerAt = due;
        scanTimer = setTimeout(scanAll, ms);
    }

    function setLinkPreviewsEnabled(enabled) {
        settingsSynced = true;
        previewsEnabled = !!enabled;
        if (scanTimer !== null) {
            clearTimeout(scanTimer);
            scanTimer = null;
            scanTimerAt = 0;
        }
        if (previewsEnabled) {
            previewCache.forEach(function(entry, key) {
                if (entry && entry.status === 'failed') cacheDelete(key);
            });
            failureUntil.clear();
            try {
                var allArticles = document.querySelectorAll(SELECTOR_ARTICLE);
                for (var a = 0; a < allArticles.length; a++) {
                    articleAttempted.delete(allArticles[a]);
                }
            } catch(_) {}
            scheduleScan(0);
            return;
        }
        try {
            var articles = document.querySelectorAll(SELECTOR_ARTICLE);
            for (var i = 0; i < articles.length; i++) {
                var cards = articles[i].querySelectorAll(SELECTOR_CARD);
                for (var c = 0; c < cards.length; c++) {
                    if (cards[c].parentElement) cards[c].parentElement.removeChild(cards[c]);
                }
                var hidden = articles[i].querySelectorAll('[data-mx-lp-hidden="1"]');
                for (var h = 0; h < hidden.length; h++) restoreFallback(hidden[h]);
            }
        } catch(_) {}
    }
    window.__mxSetLinkPreviewsEnabled = setLinkPreviewsEnabled;

    function syncPreviewSetting() {
        try {
            var invoke = window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke;
            if (typeof invoke === 'function') {
                var pending = invoke('get_link_previews_enabled');
                if (pending && typeof pending.then === 'function') {
                    pending.then(function(value) {
                        if (settingsSynced) return;
                        setLinkPreviewsEnabled(
                            typeof value === 'boolean' ? value : startupEnabled
                        );
                    }).catch(function() {
                        if (!settingsSynced) setLinkPreviewsEnabled(startupEnabled);
                    });
                    return;
                }
            }
        } catch(_) {}
        if (!settingsSynced) setLinkPreviewsEnabled(startupEnabled);
    }

    function startObserver() {
        try {
            var obs = new MutationObserver(function(muts) {
                for (var i = 0; i < muts.length; i++) {
                    var m = muts[i];
                    if (m.type === 'childList' && (m.addedNodes.length || m.removedNodes.length)) {
                        scheduleScan(SCAN_DEBOUNCE_MS);
                        return;
                    }
                    if (m.type === 'characterData') {
                        var textParent = m.target && m.target.parentElement;
                        if (textParent) {
                            if (textParent.closest(SELECTOR_CARD)) continue;
                            if (textParent.closest(SELECTOR_ARTICLE)) {
                                scheduleScan(SCAN_DEBOUNCE_MS);
                                return;
                            }
                        }
                    }
                    if (m.type === 'attributes') {
                        if (m.attributeName === 'data-mx-lp-hidden') {
                            if (m.target.getAttribute('data-mx-lp-hidden') !== '1') {
                                scheduleScan(SCAN_DEBOUNCE_MS);
                                return;
                            }
                        } else if (m.attributeName === 'href' || m.attributeName === 'aria-label') {
                            if (m.target && typeof m.target.closest === 'function'
                                    && !m.target.closest(SELECTOR_CARD)
                                    && m.target.closest(SELECTOR_ARTICLE)) {
                                scheduleScan(SCAN_DEBOUNCE_MS);
                                return;
                            }
                        }
                    }
                }
            });
            obs.observe(document.documentElement || document, {
                childList: true, subtree: true,
                characterData: true,
                attributes: true,
                attributeFilter: ['data-mx-lp-hidden', 'href', 'aria-label']
            });
        } catch(e) {
            log('observer install failed');
        }
        scheduleScan(250);
    }

    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', startObserver);
    } else {
        startObserver();
    }
    syncPreviewSetting();
    window.addEventListener('popstate', function() { scheduleScan(250); });
})();
"#;

/// Returns the link-preview initialization script with the startup setting
/// embedded as a fallback disabled state. The script stays injected so the
/// menu toggle can pause/resume it live; on every page load the script also
/// queries the Rust `get_link_previews_enabled` command for the authoritative
/// persisted setting (origin-independent, unlike sessionStorage).
fn build_link_preview_script(enabled: bool) -> String {
    format!(
        "window.__mxLinkPreviewsInitialEnabled = {};\n{}",
        if enabled { "true" } else { "false" },
        LINK_PREVIEW_SCRIPT
    )
}

/// Script evaluated in the main window to apply a menu toggle live. The
/// persisted setting is the source of truth for future page loads.
fn build_link_preview_toggle_script(enabled: bool) -> String {
    format!(
        "if (typeof window.__mxSetLinkPreviewsEnabled === 'function') {{ window.__mxSetLinkPreviewsEnabled({}); }}",
        if enabled { "true" } else { "false" }
    )
}

/// Persist the preview toggle and apply it live only after the save succeeds.
/// A failed save returns an error so the menu item can roll back its checkbox
/// instead of showing a privacy opt-out that would not survive restart.
fn apply_link_previews_toggle(app: &tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let mut settings = services::auth::load_settings(app).unwrap_or_default();
    settings.link_previews_enabled = enabled;
    services::auth::save_settings(app, &settings)?;
    if let Some(wv) = app.get_webview_window("main") {
        let script = build_link_preview_toggle_script(enabled);
        if let Err(e) = wv.eval(&script) {
            log::warn!("[MessengerX][LinkPreview] toggle eval failed: {e}");
        }
    }
    Ok(())
}

/// Overrides `window.open()` to intercept external links that Messenger opens
/// in a new tab/window.  Messenger is a React SPA that calls `window.open()`
/// for external URLs rather than navigating the main frame, so the Tauri
/// `on_navigation` callback never fires for those.
///
/// Also installs a capture-phase `click` listener on `document` as a fallback
/// for external `<a href>` links that Messenger doesn't route through
/// `window.open()` (e.g. direct anchor tags in chat).
///
/// All debug messages are forwarded to the Rust log file via `js_log` so they
/// are visible in `messengerx.log` (not just in the WebKit inspector).
///
/// Injected **at document-start** (before the page HTML is parsed).
const WINDOW_OPEN_OVERRIDE_SCRIPT: &str = r#"
(function() {
    const ALLOWED_DOMAINS = [
        'messenger.com', 'facebook.com', 'fbcdn.net', 'fbsbx.com',
        // Google domains required for the Facebook login reCAPTCHA flow.
        // Facebook redirects to accounts.google.com / recaptcha.google.com
        // during login verification — these must render inside the WebView.
        'google.com', 'gstatic.com', 'recaptcha.net'
    ];

    function jlog(msg) {
        try { window.__TAURI__.core.invoke('js_log', { message: msg }).catch(function() {}); } catch(_) {}
    }

    function isAllowedUrl(url) {
        try {
            var host = new URL(url).hostname;
            return ALLOWED_DOMAINS.some(function(d) {
                return host === d || host.endsWith('.' + d);
            });
        } catch(e) {
            return true; // non-parseable URL — let it through
        }
    }

    // Detect Facebook's link shim: l.facebook.com/l.php?u=REAL_URL
    // (also l.messenger.com/l.php?u=REAL_URL).
    // Messenger wraps all outbound links in this shim.  When the shim URL is
    // passed to window.open() it passes isAllowedUrl() (facebook.com subdomain)
    // and falls through to _originalOpen — which WKWebView silently drops
    // because WRY has no createWebViewWith UI delegate.  We extract the real
    // destination and open it via the Tauri opener instead.
    function extractLinkShimUrl(urlStr) {
        try {
            var parsed = new URL(urlStr);
            if ((parsed.hostname === 'l.facebook.com' || parsed.hostname === 'l.messenger.com')
                    && parsed.pathname === '/l.php') {
                var target = parsed.searchParams.get('u');
                // No `u` param is NOT an invalid shim — return null so callers
                // fall through to the normal policy chain (e.g. Messenger
                // OAuth/login cookie redirects navigate in-app).
                if (target === null) {
                    return null;
                }
                // Same scheme validation as resolve_facebook_shim_url in Rust:
                // the shim must resolve to an absolute http(s) URL before it
                // reaches the opener path. Validate via an actual URL parse
                // (schemes are case-insensitive, so prefix checks like
                // indexOf('https://') would wrongly reject `u=HTTPS://...`).
                try {
                    var targetUrl = new URL(target);
                    if (targetUrl.protocol === 'https:' || targetUrl.protocol === 'http:') {
                        return target;
                    }
                } catch(_) {}
                jlog('Link shim `u` param is not an http(s) URL — dropping open: ' + (target || '').slice(0, 200));
                // Distinguish "invalid shim" from "not a shim": an invalid
                // shim must NOT fall through to _originalOpen, because the
                // on_new_window popup policy allowlists *.facebook.com and
                // would load `u=javascript:...` in an embedded popup without
                // ever passing through on_navigation. Returning `false` (not
                // null) makes the window.open override drop the open.
                return false;
            }
        } catch(e) {}
        return null;
    }

    // Fallback used when the Tauri IPC bridge is unavailable or the
    // `open_external` invoke is rejected (e.g. a capability/ACL regression).
    // Navigating to a Facebook link-shim URL makes Tauri's `on_navigation`
    // policy resolve the `u` target and open it in the system browser while
    // blocking the in-app navigation. Using the shim (instead of navigating
    // straight to the target) matters for allowlisted hosts such as
    // google.com and localhost — a direct navigation would load those inside
    // the WebView instead of opening the browser.
    function openExternalFallback(urlStr, reason) {
        jlog('External open via IPC failed (' + reason + ') — falling back to link shim: ' + urlStr);
        try {
            window.location.assign(
                'https://l.facebook.com/l.php?u=' + encodeURIComponent(urlStr)
            );
        } catch(e) {
            jlog('External navigation fallback failed: ' + e);
        }
    }

    function openExternal(urlStr) {
        jlog('External URL — routing to system browser: ' + urlStr);
        try {
            var invoke = window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke;
            if (typeof invoke !== 'function') {
                openExternalFallback(urlStr, 'IPC bridge missing');
                return;
            }
            var pending = invoke('open_external', { url: urlStr });
            if (pending && typeof pending.catch === 'function') {
                pending.catch(function(e) {
                    openExternalFallback(urlStr, 'invoke rejected: ' + e);
                });
            }
        } catch(e) {
            openExternalFallback(urlStr, 'invoke threw: ' + e);
        }
    }

    // Injected preview cards live in message articles and may point at
    // allowlisted hosts such as docs.google.com. Their click listener needs
    // the same open_external + link-shim fallback path used by external links.
    window.__mxOpenExternal = openExternal;

    // -----------------------------------------------------------------------
    // 1. window.open() override
    // -----------------------------------------------------------------------
    var _originalOpen = window.open;
    window.open = function(url, target, features) {
        var urlStr = url ? String(url) : '';
        var featStr = features ? String(features) : '';
        jlog('window.open intercepted: url=' + urlStr + ' target=' + (target||'') + ' features=' + featStr);

        var parsedOpen = null;
        try { parsedOpen = urlStr ? new URL(urlStr) : null; } catch(e) {}
        var isOpenHttp = parsedOpen
            && (parsedOpen.protocol === 'http:' || parsedOpen.protocol === 'https:');

        if (isOpenHttp) {
            // Check for the Facebook/Messenger link shim BEFORE isAllowedUrl,
            // because l.facebook.com IS an allowed domain but window.open()
            // with that URL would be silently dropped by WKWebView (no
            // createWebViewWith UI delegate in WRY).
            var realUrl = extractLinkShimUrl(urlStr);
            if (realUrl === false) {
                // Invalid shim (`u` present but not an http(s) URL): drop the
                // open entirely instead of letting _originalOpen create an
                // embedded popup (on_new_window allowlists *.facebook.com and
                // would bypass the on_navigation scheme validation).
                jlog('Invalid link shim — open dropped: ' + urlStr.slice(0, 200));
                return null;
            }
            if (realUrl) {
                jlog('Link shim in window.open — routing real URL to browser: ' + realUrl);
                openExternal(realUrl);
                return null;
            }
            if (!isAllowedUrl(urlStr)) {
                openExternal(urlStr);
                return null;
            }
        }

        var result = _originalOpen.call(this, url, target, features);
        jlog('window.open result: ' + (result ? 'WindowProxy' : 'null'));

        // WKWebView does not call createWebViewWith for blank-URL opens so
        // _originalOpen returns null.  Messenger uses window.open('','') or
        // window.open('about:blank','') to get a window handle synchronously,
        // then navigates it via popup.location.href once call signalling
        // completes.  Install a Proxy that intercepts that navigation and
        // delegates to the open_popup IPC command so Rust creates a proper
        // Tauri window.
        var isBlankOpen = result === null && (!urlStr || urlStr === 'about:blank');
        if (isBlankOpen) {
            jlog('[CallPopup] blank window.open returned null — installing popup proxy');
            var proxyNavigated = false;
            function navigatePopup(dest) {
                if (proxyNavigated || !dest || typeof dest !== 'string') return;
                // Resolve relative URLs (e.g. /groupcall/ROOM:/?...) against
                // the current page origin so they become absolute https:// URLs.
                try { dest = new URL(dest, window.location.href).toString(); } catch(e) {}
                if (!dest.startsWith('http://') && !dest.startsWith('https://')) return;
                // The open_popup command builds its WebView without an
                // on_navigation policy, so shim URLs must be resolved/validated
                // here the same way the on_new_window policy does via
                // popup_shim_decision — otherwise an l.facebook.com/l.php?u=…
                // blank-open lands in an unvalidated embedded popup. An
                // invalid shim (`false`) is dropped entirely.
                var shimRealUrl = extractLinkShimUrl(dest);
                if (shimRealUrl === false) {
                    jlog('[CallPopup] invalid link shim — popup open dropped: ' + dest.slice(0, 200));
                    return;
                }
                if (shimRealUrl) {
                    jlog('[CallPopup] link shim resolved to real URL — routing to browser: ' + shimRealUrl);
                    openExternal(shimRealUrl);
                    proxyNavigated = true;
                    return;
                }
                proxyNavigated = true;
                jlog('[CallPopup] popup proxy navigating to: ' + dest);
                try {
                    window.__TAURI__.core.invoke('open_popup', { url: dest });
                } catch(e) {
                    jlog('[CallPopup] open_popup IPC failed: ' + e);
                }
            }
            var locationProxy = new Proxy({}, {
                get: function(obj, prop) {
                    if (prop === 'assign')  return function(u) { navigatePopup(String(u)); };
                    if (prop === 'replace') return function(u) { navigatePopup(String(u)); };
                    if (prop === 'href')    return obj.href || '';
                    return obj[prop];
                },
                set: function(obj, prop, value) {
                    jlog('[CallPopup] location.' + String(prop) + ' = ' + String(value));
                    if (prop === 'href') navigatePopup(String(value));
                    obj[prop] = value;
                    return true;
                }
            });
            return new Proxy({}, {
                get: function(obj, prop) {
                    if (prop === 'location')    return locationProxy;
                    if (prop === 'closed')      return false;
                    if (prop === 'close')       return function() { jlog('[CallPopup] popup proxy close()'); };
                    if (prop === 'focus')       return function() {};
                    if (prop === 'postMessage') return function(msg) { jlog('[CallPopup] postMessage: ' + JSON.stringify(msg)); };
                    return obj[prop];
                },
                set: function(obj, prop, value) {
                    jlog('[CallPopup] popup proxy set: ' + String(prop));
                    if (prop === 'location') {
                        if (typeof value === 'string') navigatePopup(value);
                        else if (value && typeof value.href === 'string') navigatePopup(value.href);
                    }
                    obj[prop] = value;
                    return true;
                }
            });
        }

        return result;
    };

    // -----------------------------------------------------------------------
    // 2. Capture-phase <a href> click interceptor (fallback for anchor tags)
    // -----------------------------------------------------------------------
    document.addEventListener('click', function(e) {
        var el = e.target;
        // Walk up the DOM to find the nearest <a> ancestor.
        while (el && el.tagName !== 'A') { el = el.parentElement; }
        if (!el) return;
        var href = el.getAttribute('href');
        if (!href) return;

        // Resolve to absolute URL.
        var urlStr;
        try { urlStr = new URL(href, window.location.href).toString(); } catch(_) { return; }
        jlog('click interceptor: href=' + urlStr);

        // ── Blob URL → Save-As dialog ─────────────────────────────
        if (urlStr.startsWith('blob:')) {
            e.preventDefault();
            e.stopPropagation();
            var suggestedName = el.getAttribute('download') || 'download';
            downloadSaveAs(urlStr, suggestedName);
            return;
        }

        if (!urlStr.startsWith('http://') && !urlStr.startsWith('https://')) return;
        if (isAllowedUrl(urlStr)) return; // allowed — let Tauri handle it

        e.preventDefault();
        e.stopPropagation();
        openExternal(urlStr);
    }, true /* capture phase */);

    // -----------------------------------------------------------------------
    // 2.5 Download Save-As — blob URL → native Save As dialog
    // -----------------------------------------------------------------------
    async function downloadSaveAs(blobUrl, suggestedFilename) {
        try {
            // 1. Fetch the blob data first. The file extension must be
            //    resolved BEFORE the save dialog: `write_file_bytes` enforces
            //    exact-path approval, so appending an extension after the
            //    dialog would make the approved path and the written path
            //    differ and the download would be rejected.
            jlog('download save-as: fetching ' + blobUrl);
            var response = await fetch(blobUrl);

            var name = String(suggestedFilename || 'download');
            var lastSlash = Math.max(name.lastIndexOf('/'), name.lastIndexOf('\\'));
            if (name.lastIndexOf('.') <= lastSlash) {
                var ct = (response.headers.get('Content-Type') || '');
                var semi = ct.indexOf(';');
                if (semi >= 0) ct = ct.substring(0, semi);
                ct = ct.trim();
                var ext = ({
                    'image/jpeg': '.jpg',  'image/png': '.png',
                    'image/gif': '.gif',   'image/webp': '.webp',
                    'image/bmp': '.bmp',   'image/svg+xml': '.svg',
                    'application/pdf': '.pdf', 'video/mp4': '.mp4',
                    'video/webm': '.webm', 'audio/mpeg': '.mp3',
                    'audio/ogg': '.ogg',
                })[ct] || '';
                if (ext) name += ext;
            }

            // 2. Show native "Save As" dialog (async, non-blocking).
            var path = await window.__TAURI__.core.invoke('pick_save_path', {
                suggestedFilename: name
            });
            if (!path) {
                jlog('download save-as: user cancelled');
                return;
            }

            // 3. Convert the response to a byte array and write to the exact
            //    approved path (no post-dialog rewriting).
            var buffer = await response.arrayBuffer();
            var data = Array.from(new Uint8Array(buffer));

            jlog('download save-as: writing ' + data.length + ' bytes to ' + path);
            await window.__TAURI__.core.invoke('write_file_bytes', {
                path: path,
                data: data
            });

            jlog('download save-as: done → ' + path);
        } catch(e) {
            jlog('download save-as error: ' + (e.message || e));
        }
    }

    jlog('window.open override + click interceptor installed');
})();
"#;

/// Phase A diagnostic script (v1.3.23+).
///
/// Read-only instrumentation only — does **NOT** modify any Messenger behavior.
/// Logs are sent through `js_log` with the `[DiagJS]` prefix so they land in the
/// Rust log file alongside everything else.
///
/// What it captures:
/// 1. **A5 page-loaded ping** — fires once `DOMContentLoaded` plus once on
///    `load`, including `performance.now()` and a tiny set of WebView/UA
///    fingerprints. Used to confirm Win11 first-paint timing (H3).
/// 2. **A6 WebSocket proxy** — wraps `WebSocket.prototype.send` and the
///    `message` event listener registration, plus subscribes to `addEventListener`
///    so we can log incoming frames (count + size only — never payload bodies)
///    grouped per-URL. This is the read-only foundation for Phase C, and it
///    also tells us whether MQTT-over-WS is even reaching the page.
/// 3. **A6 fetch / XHR proxy** — wraps `fetch()` and `XMLHttpRequest.open()`
///    and logs only requests whose URL matches Messenger graph/messaging
///    endpoints. Method + URL + status only; no payload.
/// 4. **Focus / visibility heartbeat** — once per 30 s logs
///    `document.hasFocus()`, `document.visibilityState`, `document.hidden`.
///    Used to corroborate Linux Wayland focus-gating hypothesis (H2).
///
/// All loggers are throttled / capped so the log file does not explode.
const DIAGNOSTIC_TELEMETRY_SCRIPT: &str = concat!(
    r#"
(function() {
    var APP_VERSION = ""#,
    env!("CARGO_PKG_VERSION"),
    r#"";
    function dlog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[DiagJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    // -----------------------------------------------------------------------
    // 0. Early IPC availability probe (Fix 4 / Phase B diagnostics)
    //
    //    This MUST run before any other code so we know whether subsequent
    //    dlog() calls will actually reach the Rust log file.
    //
    //    On Linux VMware / AppImage with EGL/DRI3 degradation, WebKitGTK can
    //    fail to inject window.__TAURI__ into the page context even though
    //    initialization_scripts normally deliver it unconditionally.  When that
    //    happens every dlog() is silently swallowed — resulting in zero JS log
    //    lines in messengerx.log (exact symptom observed in Phase A Linux logs).
    //
    //    We emit a console.log in addition to dlog() so that the probe result
    //    is visible in the WebKit inspector even if IPC is broken.
    // -----------------------------------------------------------------------
    var _ipcAvailable = false;
    var _ipcDiag = 'unknown';
    try {
        var _tauriType  = typeof window.__TAURI__;
        var _coreType   = (_tauriType !== 'undefined') ? typeof window.__TAURI__.core   : 'n/a';
        var _invokeType = (_coreType  !== 'n/a')       ? typeof window.__TAURI__.core.invoke : 'n/a';
        _ipcAvailable = (_invokeType === 'function');
        _ipcDiag = 'tauriType=' + _tauriType
                 + ' coreType='   + _coreType
                 + ' invokeType=' + _invokeType;
    } catch(e) {
        _ipcDiag = 'probe-threw: ' + String(e);
    }
    // Always emit to console (visible in WebKit inspector regardless of IPC).
    try {
        console.log('[MessengerX][DiagJS][IPCProbe] ipcAvailable=' + _ipcAvailable + ' ' + _ipcDiag);
    } catch(_) {}
    // Also attempt dlog — will succeed only if IPC works.
    dlog('[IPCProbe] ipcAvailable=' + _ipcAvailable + ' ' + _ipcDiag);

    // -----------------------------------------------------------------------
    // 0b. Phase M trace — document-start beacon + SPA navigation wrappers.
    //
    //     `[DocStart]` is emitted at the earliest possible moment after the
    //     init script runs (before any DOMContentLoaded handlers fire).  Its
    //     `perfNow` value lets us cross-correlate with the Rust-side
    //     `[PageLoad] event=Started` log to identify whether the Win11 27 s
    //     white-screen gap lives in:
    //       (a) WebView2 → first-byte (large [DocStart] perfNow), or
    //       (b) document-start → DOMContentLoaded (small perfNow, large
    //           [PageLoaded] domcontentloaded delta), or
    //       (c) SPA hydration after DCL (visible via the history wrappers).
    //
    //     The history wrappers log every pushState/replaceState/popstate so
    //     Messenger's client-side router transitions during boot become
    //     traceable (e.g. `/` → `/t/<thread>` after auth restore).
    // -----------------------------------------------------------------------
    try {
        var _docStartPerfNow = (typeof performance !== 'undefined' && performance.now)
            ? Math.round(performance.now()) : -1;
        var _docStartUrl = (location && location.href) ? location.href.slice(0, 160) : '';
        dlog('[DocStart] perfNow=' + _docStartPerfNow + ' readyState=' + document.readyState + ' url=' + _docStartUrl);
    } catch(_) {}

    try {
        function _logHistory(kind, urlArg) {
            try {
                var perfNow = (typeof performance !== 'undefined' && performance.now)
                    ? Math.round(performance.now()) : -1;
                var resolved = '';
                try { resolved = new URL(String(urlArg || ''), location.href).href.slice(0, 160); }
                catch(_) { resolved = String(urlArg || '').slice(0, 160); }
                var current = (location && location.href) ? location.href.slice(0, 160) : '';
                dlog('[Nav][' + kind + '] perfNow=' + perfNow + ' to=' + resolved + ' from=' + current);
            } catch(_) {}
        }
        var _origPush = history.pushState;
        history.pushState = function(state, title, url) {
            _logHistory('pushState', url);
            return _origPush.apply(this, arguments);
        };
        var _origReplace = history.replaceState;
        history.replaceState = function(state, title, url) {
            _logHistory('replaceState', url);
            return _origReplace.apply(this, arguments);
        };
        window.addEventListener('popstate', function() {
            _logHistory('popstate', location.href);
        });
    } catch(_) {}

    // -----------------------------------------------------------------------
    // 0c. Global JS error & unhandled-rejection capture.
    //     Logs every uncaught exception and unhandled Promise rejection so
    //     we can diagnose Messenger SPA failures (e.g. file upload picker
    //     opens but the upload itself silently dies because of a JS crash).
    // -----------------------------------------------------------------------
    try {
        window.addEventListener('error', function(e) {
            try {
                var msg = (e && e.message) ? String(e.message) : 'unknown';
                var file = (e && e.filename) ? String(e.filename) : '';
                var line = (e && e.lineno) ? e.lineno : 0;
                var col = (e && e.colno) ? e.colno : 0;
                var errObj = (e && e.error) ? String(e.error) : '';
                var summary = '[JSERR] ' + msg + ' @ ' + file + ':' + line + ':' + col;
                if (errObj && errObj !== msg) summary += ' | ' + errObj.slice(0, 200);
                dlog(summary.slice(0, 500));
            } catch(_) {}
        });
        window.addEventListener('unhandledrejection', function(e) {
            try {
                var reason = (e && e.reason) ? String(e.reason) : 'unknown';
                dlog('[JSERR] unhandledrejection: ' + reason.slice(0, 400));
            } catch(_) {}
        });
        dlog('[ErrorTrap] global error listeners installed');
    } catch(_) {}

    // -----------------------------------------------------------------------
    // 0d. File input / paste / drag-drop telemetry.
    //     When Messenger's attachment flow silently fails we need to know
    //     whether the browser event fired at all (picker opened) and whether
    //     the files actually reached the page.
    // -----------------------------------------------------------------------
    try {
        var         _fileTrapLogged = {};
        function _fileTrapLog(key, msg) {
            if (_fileTrapLogged[key]) return;
            _fileTrapLogged[key] = true;
            dlog(msg);
        }
        // Paste events are logged per-event by DRAG_DROP_LOGGER_SCRIPT
        // ([DragDropJS]); no duplicate listener here.
        document.addEventListener('dragover', function(e) {
            _fileTrapLog('dragover', '[FileTrap] dragover');
        });
        document.addEventListener('drop', function(e) {
            try {
                var files = (e.dataTransfer && e.dataTransfer.files) ? e.dataTransfer.files.length : 0;
                _fileTrapLog('drop', '[FileTrap] drop files=' + files);
            } catch(_) {}
        });
        // Intercept <input type="file"> changes via delegation and mutation.
        document.addEventListener('change', function(e) {
            try {
                var t = e.target;
                if (t && t.tagName === 'INPUT' && t.type === 'file') {
                    var fcount = (t.files && t.files.length) ? t.files.length : 0;
                    var fname = (fcount > 0 && t.files[0].name) ? t.files[0].name : '';
                    dlog('[FileTrap] input[type=file] change files=' + fcount + ' first=' + fname.slice(0, 60));
                }
            } catch(_) {}
        });
        // Also watch for dynamically created file inputs.
        var _fileObs = new MutationObserver(function(muts) {
            for (var mi = 0; mi < muts.length; mi++) {
                var added = muts[mi].addedNodes;
                for (var ai = 0; ai < added.length; ai++) {
                    var n = added[ai];
                    if (n.tagName === 'INPUT' && n.type === 'file') {
                        dlog('[FileTrap] <input type=file> dynamically added');
                    }
                }
            }
        });
        if (document.body) {
            _fileObs.observe(document.body, { childList: true, subtree: true });
        } else {
            document.addEventListener('DOMContentLoaded', function() {
                if (document.body) _fileObs.observe(document.body, { childList: true, subtree: true });
            });
        }
        dlog('[FileTrap] file/drag listeners installed (paste handled by DragDropJS)');
    } catch(_) {}

    // -----------------------------------------------------------------------
    // 1. Page-loaded ping (A5)
    // -----------------------------------------------------------------------
    var pingedDomReady = false;
    var pingedLoad = false;
    function pingPageLoaded(stage) {
        try {
            var nowMs = (typeof performance !== 'undefined' && performance.now)
                ? Math.round(performance.now()) : -1;
            var info = {
                v: APP_VERSION,
                stage: stage,
                t: nowMs,
                url: (location && location.href ? location.href.slice(0, 120) : ''),
                ua: (navigator && navigator.userAgent ? navigator.userAgent.slice(0, 80) : ''),
                visible: (document && document.visibilityState) ? document.visibilityState : '?',
                focus: (document && typeof document.hasFocus === 'function') ? !!document.hasFocus() : null
            };
            dlog('[PageLoaded] ' + JSON.stringify(info));
        } catch(_) {}
    }
    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', function() {
            if (pingedDomReady) return;
            pingedDomReady = true;
            pingPageLoaded('domcontentloaded');
        });
    } else {
        pingedDomReady = true;
        pingPageLoaded('already-interactive');
    }
    window.addEventListener('load', function() {
        if (pingedLoad) return;
        pingedLoad = true;
        pingPageLoaded('load');
    });

    // -----------------------------------------------------------------------
    // 4. Focus / visibility heartbeat — done early so we have data even if
    //    other hooks fail.
    // -----------------------------------------------------------------------
    setInterval(function() {
        try {
            var info = {
                hasFocus: (typeof document.hasFocus === 'function') ? !!document.hasFocus() : null,
                visibility: document.visibilityState || '?',
                hidden: !!document.hidden,
                url: location.pathname + location.search.slice(0, 40)
            };
            dlog('[FocusHB] ' + JSON.stringify(info));
        } catch(_) {}
    }, 30000);

    // -----------------------------------------------------------------------
    // 2. WebSocket proxy (read-only) — counts frames per URL, throttled flush.
    // -----------------------------------------------------------------------
    try {
        var wsStats = Object.create(null);
        var wsFlushPending = false;
        function wsFlush() {
            wsFlushPending = false;
            try {
                var keys = Object.keys(wsStats);
                if (keys.length === 0) return;
                var summary = [];
                for (var i = 0; i < keys.length && i < 6; i++) {
                    var k = keys[i];
                    var s = wsStats[k];
                    summary.push({ url: k.slice(0, 60), out: s.out, in: s.in, bytes: s.bytes });
                }
                dlog('[WS] ' + JSON.stringify(summary));
                wsStats = Object.create(null);
            } catch(_) {}
        }
        function wsScheduleFlush() {
            if (wsFlushPending) return;
            wsFlushPending = true;
            setTimeout(wsFlush, 5000);
        }
        function wsBumpStats(url, dir, bytes) {
            try {
                var k = (url || '?').replace(/^wss?:\/\//, '').slice(0, 80);
                if (!wsStats[k]) wsStats[k] = { out: 0, in: 0, bytes: 0 };
                if (dir === 'in') wsStats[k].in++; else wsStats[k].out++;
                wsStats[k].bytes += (bytes | 0);
                wsScheduleFlush();
            } catch(_) {}
        }
        var NativeWS = window.WebSocket;
        if (NativeWS && NativeWS.prototype) {
            var origSend = NativeWS.prototype.send;
            NativeWS.prototype.send = function(data) {
                try {
                    var n = 0;
                    if (typeof data === 'string') n = data.length;
                    else if (data && data.byteLength != null) n = data.byteLength;
                    wsBumpStats(this.url, 'out', n);
                } catch(_) {}
                return origSend.apply(this, arguments);
            };
            var origAddEvt = NativeWS.prototype.addEventListener;
            NativeWS.prototype.addEventListener = function(type, listener, options) {
                if (type === 'message' && typeof listener === 'function') {
                    var url = this.url;
                    var wrapped = function(ev) {
                        try {
                            var n = 0;
                            if (ev && ev.data) {
                                if (typeof ev.data === 'string') n = ev.data.length;
                                else if (ev.data.byteLength != null) n = ev.data.byteLength;
                                else if (ev.data.size != null) n = ev.data.size;
                            }
                            wsBumpStats(url, 'in', n);
                        } catch(_) {}
                        return listener.apply(this, arguments);
                    };
                    return origAddEvt.call(this, type, wrapped, options);
                }
                return origAddEvt.apply(this, arguments);
            };
            // Also instrument onmessage setter (Messenger uses both APIs).
            try {
                var desc = Object.getOwnPropertyDescriptor(NativeWS.prototype, 'onmessage');
                if (desc && desc.set) {
                    Object.defineProperty(NativeWS.prototype, 'onmessage', {
                        configurable: true,
                        enumerable: desc.enumerable,
                        get: desc.get,
                        set: function(fn) {
                            var url = this.url;
                            if (typeof fn === 'function') {
                                var wrapped = function(ev) {
                                    try {
                                        var n = 0;
                                        if (ev && ev.data) {
                                            if (typeof ev.data === 'string') n = ev.data.length;
                                            else if (ev.data.byteLength != null) n = ev.data.byteLength;
                                            else if (ev.data.size != null) n = ev.data.size;
                                        }
                                        wsBumpStats(url, 'in', n);
                                    } catch(_) {}
                                    return fn.apply(this, arguments);
                                };
                                return desc.set.call(this, wrapped);
                            }
                            return desc.set.call(this, fn);
                        }
                    });
                }
            } catch(_) {}
            dlog('[WS] proxy installed');
        }
    } catch(e) {
        dlog('[WS] install FAILED: ' + (e && e.message ? e.message : String(e)));
    }

    // -----------------------------------------------------------------------
    // 3. fetch / XHR proxy (read-only) — only logs Messenger messaging URLs.
    // -----------------------------------------------------------------------
    try {
        var URL_RE = /(\/messaging\/|\/api\/graphql\/|\/sync\/|\/lsr\b|graphql)/i;
        var origFetch = window.fetch;
        if (typeof origFetch === 'function') {
            window.fetch = function(input, init) {
                var url = '';
                try {
                    url = (typeof input === 'string') ? input : (input && input.url) || '';
                } catch(_) {}
                var method = (init && init.method) || 'GET';
                var matched = URL_RE.test(url);
                var p = origFetch.apply(this, arguments);
                if (matched && p && typeof p.then === 'function') {
                    p.then(function(resp) {
                        try {
                            dlog('[Fetch] ' + method + ' ' + (url.length > 80 ? url.slice(0, 80) + '..' : url)
                                + ' -> ' + (resp ? resp.status : '?'));
                        } catch(_) {}
                    }, function(err) {
                        try {
                            dlog('[Fetch] ' + method + ' ' + url.slice(0, 80) + ' ERR ' + (err && err.message ? err.message : String(err)));
                        } catch(_) {}
                    });
                }
                return p;
            };
        }
        var XHRProto = window.XMLHttpRequest && window.XMLHttpRequest.prototype;
        if (XHRProto) {
            // Fresh per-open listener with a FROZEN snapshot of that open's
            // metadata: a superseded (aborted) loadend that fires after a
            // later open() sees a different generation id and is ignored, and
            // re-installing (remove previous, attach new) keeps exactly one
            // handler so reused XHR objects never accumulate duplicates.
            var diagOpenCounter = 0;
            var origOpen = XHRProto.open;
            XHRProto.open = function(method, url) {
                try {
                    var matched = URL_RE.test(url || '');
                    // Update per-open match state even for non-matching URLs
                    // so a reused XHR cannot log stale URL/method data.
                    this.__mxDiagMatched = matched;
                    this.__mxDiagMethod = method;
                    this.__mxDiagUrl = url;
                    var diagOpenId = ++diagOpenCounter;
                    this.__mxDiagOpenId = diagOpenId;
                    if (matched) {
                        if (this.__mxDiagLoadendHandler) {
                            this.removeEventListener('loadend', this.__mxDiagLoadendHandler);
                        }
                        var self = this;
                        var diagMethod = String(method);
                        var diagUrl = String(url || '');
                        var handler = function() {
                            try {
                                if (self.__mxDiagOpenId !== diagOpenId) return;
                                dlog('[XHR] ' + diagMethod + ' '
                                    + diagUrl.slice(0, 80) + ' -> ' + self.status);
                            } catch(_) {}
                        };
                        this.addEventListener('loadend', handler);
                        this.__mxDiagLoadendHandler = handler;
                    }
                } catch(_) {}
                return origOpen.apply(this, arguments);
            };
        }
        dlog('[HTTP] proxies installed');
    } catch(e) {
        dlog('[HTTP] install FAILED: ' + (e && e.message ? e.message : String(e)));
    }

    // -----------------------------------------------------------------------
    // 5. "Facebook user" broken conversation detection & auto-redirect.
    //
    //    On startup Messenger sometimes loads the last conversation URL but
    //    renders a broken "Facebook user" placeholder instead of the actual
    //    chat.  This appears to be a Messenger SPA fallback when conversation
    //    data fails to hydrate.
    //
    //    We redirect ONCE per session (tracked via sessionStorage) to avoid
    //    an infinite loop: Messenger's client-side router restores the last
    //    conversation after navigating to messenger.com, which would trigger
    //    the detector again.  We also clear the persisted last_messenger_url
    //    via Rust so the next startup does not restore the broken thread.
    // -----------------------------------------------------------------------
    try {
        var _fbUserCheckCount = 0;
        var _fbUserMaxChecks = 40;   // 40 * 500ms = 20s window
        var _fbUserInterval = 500;   // check every 500ms
        function _checkFacebookUser() {
            try {
                _fbUserCheckCount++;
                if (_fbUserCheckCount > _fbUserMaxChecks) return;
                // Prevent redirect loop: only redirect once per session.
                if (sessionStorage && sessionStorage.getItem('_mx_fbuser_redirect')) return;
                var path = (location && location.pathname) || '';
                if (!path.startsWith('/t/')) return;
                // Look for "Facebook user" text in the document.
                // Messenger renders this as the conversation header when the
                // thread fails to load.  We scan the whole document because
                // the exact element varies (h2, span, div depending on DOM
                // version).
                var text = document.body ? document.body.innerText || document.body.textContent || '' : '';
                if (text.indexOf('Facebook user') >= 0) {
                    dlog('[FBUserDetect] Broken conversation detected on ' + path + ' — hiding glitch, waiting for hydration');
                    // Mark session so we don't act again.
                    try { sessionStorage.setItem('_mx_fbuser_redirect', '1'); } catch(_) {}
                    // Clear the persisted last_messenger_url in Rust so the
                    // next startup does not restore this broken thread.
                    try {
                        window.__TAURI__.core.invoke('clear_last_messenger_url');
                    } catch(_) {}
                    // Hide the broken header element(s) so the user never sees
                    // "Facebook user".  Messenger hydrates the real data in
                    // the background; when it arrives the hidden elements are
                    // replaced automatically.
                    try {
                        var _fbUserStyle = document.createElement('style');
                        _fbUserStyle.id = '_mx_fbuser_hide';
                        _fbUserStyle.textContent = '[data-pagelet="MWThreadList"] h2, [data-pagelet="MWThreadList"] span, div[role="main"] h2 { visibility:hidden !important; }';
                        document.head.appendChild(_fbUserStyle);
                    } catch(_) {}
                    // Poll until the real conversation title appears, then
                    // remove the hide rule.
                    var _fbUserHidePoll = 0;
                    function _unhideWhenReady() {
                        _fbUserHidePoll++;
                        if (_fbUserHidePoll > 30) { // 15s max
                            try { var s = document.getElementById('_mx_fbuser_hide'); if (s) s.remove(); } catch(_) {}
                            return;
                        }
                        var t2 = document.body ? document.body.innerText || '' : '';
                        if (t2.indexOf('Facebook user') < 0) {
                            // Real data loaded — unhide.
                            try { var s = document.getElementById('_mx_fbuser_hide'); if (s) s.remove(); } catch(_) {}
                            dlog('[FBUserDetect] Real conversation data loaded — unhiding');
                            return;
                        }
                        setTimeout(_unhideWhenReady, 500);
                    }
                    setTimeout(_unhideWhenReady, 500);
                    return;
                }
                setTimeout(_checkFacebookUser, _fbUserInterval);
            } catch(_) {}
        }
        // Start checking 500ms after DOM ready — if Messenger fails to
        // hydrate, the "Facebook user" text usually appears very quickly.
        if (document.readyState === 'loading') {
            document.addEventListener('DOMContentLoaded', function() {
                setTimeout(_checkFacebookUser, 500);
            });
        } else {
            setTimeout(_checkFacebookUser, 500);
        }
    } catch(_) {}

    dlog('[Init] diagnostic telemetry v=' + APP_VERSION + ' ready');
})();
"#
);

/// Hooks `HTMLAudioElement.prototype.play` to log every audio playback event
/// initiated by the Messenger page (notification sounds, ringtones, call alerts,
/// etc.) to the Rust log file via `js_log`.
///
/// Log prefix: `[AudioJS]`.  Correlate with `[AudioRust]` Rust-side log lines
/// (emitted in `show_via_notify_send` / `show_via_tauri_plugin` / macOS
/// `show_via_user_notifications` when `silent=false`) to detect whether OS sound
/// is played twice: once by Messenger's own `<audio>` element and once by the
/// native notification sound hint we request.
const AUDIO_HOOK_SCRIPT: &str = concat!(
    r#"
(function() {
    var APP_VERSION = ""#,
    env!("CARGO_PKG_VERSION"),
    r#"";

    function alog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[AudioJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    // Intercept every HTMLAudioElement.play() call made by Messenger.
    // Reports: src (truncated), readyState, paused, muted so we can tell
    // whether it is a real notification sound or a prefetch / silent preload.
    try {
        var _origPlay = HTMLAudioElement.prototype.play;
        HTMLAudioElement.prototype.play = function() {
            try {
                var src = this.src || this.currentSrc || '(no-src)';
                if (src.length > 120) { src = src.slice(0, 117) + '...'; }
                alog('[play] src=' + JSON.stringify(src)
                    + ' readyState=' + this.readyState
                    + ' paused=' + this.paused
                    + ' muted=' + this.muted
                    + ' volume=' + (Math.round(this.volume * 100) / 100)
                    + ' v=' + APP_VERSION);
            } catch(_) {}
            return _origPlay.apply(this, arguments);
        };
        alog('[init] HTMLAudioElement.prototype.play hooked v=' + APP_VERSION);
    } catch(e) {
        alog('[init] hook FAILED: ' + (e && e.message ? e.message : String(e)));
    }
})();
"#
);

/// JavaScript snippet that captures failed media-resource loads (`<img>`,
/// `<video>`, `<audio>`, `<source>`) at the `window` capture phase and forwards
/// each unique failed URL to the Rust log file via `js_log`.
///
/// This is passive diagnostic telemetry: it fires only when a media element
/// fails to load (network error, blocked CDN domain, etc.) and deduplicates
/// within the same page-load so the log is not flooded on retry loops.
///
/// Use-case: Linux users with DNS-level ad-blockers on their router may have
/// certain CDN domains blocked.  GIFs and videos served from different CDN
/// endpoints for DMs vs group chats may be affected differently.  The logged
/// URL tells us (and the user) exactly which domain is being blocked without
/// requiring them to open browser DevTools.
///
/// Log prefix: `[MediaErrorJS]`.
const MEDIA_ERROR_LOGGER_SCRIPT: &str = concat!(
    r#"
(function() {
    var APP_VERSION = ""#,
    env!("CARGO_PKG_VERSION"),
    r#"";

    function mlog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[MediaErrorJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    // Dedup set: only the first failure per URL per page-load is logged so
    // that retry loops don't flood the log file.  Keyed on the full raw URL
    // so that long URLs differing only in their query string are not collapsed.
    var _seen = new Set();
    // Track load-start times for media elements to compute load duration on error.
    var _loadStartTimes = new Map();

    function isMediaElement(t) {
        return (t instanceof HTMLImageElement  ||
                t instanceof HTMLVideoElement  ||
                t instanceof HTMLAudioElement  ||
                t instanceof HTMLSourceElement);
    }

    function getMediaInfo(t) {
        var tag = t.tagName ? t.tagName.toLowerCase() : 'unknown';
        var isGif = false;
        try {
            if (t.src) isGif = t.src.toLowerCase().endsWith('.gif');
            if (!isGif && t.currentSrc) isGif = t.currentSrc.toLowerCase().endsWith('.gif');
        } catch(_) {}
        var naturalSize = '';
        try {
            if (t.naturalWidth !== undefined && t.naturalHeight !== undefined) {
                naturalSize = t.naturalWidth + 'x' + t.naturalHeight;
            }
        } catch(_) {}
        return { tag: tag, isGif: isGif, naturalSize: naturalSize };
    }

    // Listen for loadstart on media elements to measure load duration.
    try {
        document.addEventListener('loadstart', function(e) {
            try {
                var t = e.target;
                if (!isMediaElement(t)) return;
                var src = t.src || t.currentSrc || '';
                if (src) _loadStartTimes.set(src, performance.now());
            } catch(_) {}
        }, true);
    } catch(e) { mlog('loadstart listener FAILED: ' + (e && e.message ? e.message : String(e))); }

    try {
        window.addEventListener('error', function(e) {
            try {
                var t = e.target;
                if (!isMediaElement(t)) {
                    return;
                }
                // t.src / t.currentSrc covers <img>, <video>, <audio>, and
                // <source> inside <video>/<audio>.  For <source> inside
                // <picture>, the browser uses srcset rather than src, so fall
                // back to the first URL token in srcset when src is empty.
                var _srcset = t.srcset && t.srcset.split(',')[0].trim().split(/\s+/)[0];
                var src = t.src || t.currentSrc || _srcset || '(no-src)';
                // Dedup on the full raw URL before sanitising — prevents
                // collisions between long URLs that share the same first N chars.
                if (_seen.has(src)) { return; }
                _seen.add(src);
                // Log only scheme+host+path; strip query string and fragment so
                // that CDN signatures/tokens are not captured in log files that
                // users share in bug reports.
                 var display = src;
                 try { var u = new URL(src); display = u.origin + u.pathname; } catch(_) {
                     // src is a relative URL or opaque string — strip query/fragment
                     // with a regex so tokens can't leak even when URL parsing fails.
                     display = src.replace(/[?#].*$/, '');
                 }
                if (display.length > 200) { display = display.slice(0, 197) + '...'; }
                var info = getMediaInfo(t);
                var loadMs = '';
                if (_loadStartTimes.has(src)) {
                    loadMs = ' loadMs=' + Math.round(performance.now() - _loadStartTimes.get(src));
                }
                mlog('failed <' + info.tag + '> src=' + JSON.stringify(display) +
                     ' isGif=' + info.isGif +
                     (info.naturalSize ? ' size=' + info.naturalSize : '') +
                     loadMs +
                     ' v=' + APP_VERSION);
            } catch(_) {}
        }, true /* capture phase — catches errors from same-origin frames; cross-origin iframes excluded by browser SOP */);
        mlog('listener registered v=' + APP_VERSION);
    } catch(e) {
        mlog('register FAILED: ' + (e && e.message ? e.message : String(e)));
    }
})();
"#
);

/// Verbose media load logger — logs successful loads of images, videos, and GIFs
/// so we can diagnose intermittent attachment failures (e.g. GIFs that load only
/// after restart, videos that show the "sorry you're having trouble" banner).
const MEDIA_LOAD_LOGGER_SCRIPT: &str = concat!(
    r#"
(function() {
    var APP_VERSION = ""#,
    env!("CARGO_PKG_VERSION"),
    r#"";

    function mlog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[MediaLoadJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    var _loadLogged = new Set();

    function logMediaLoad(t) {
        try {
            var tag = t.tagName ? t.tagName.toLowerCase() : 'unknown';
            var src = t.src || t.currentSrc || '';
            if (!src) return;
            // Dedup per page-load
            var key = tag + '|' + src;
            if (_loadLogged.has(key)) return;
            _loadLogged.add(key);
            var isGif = src.toLowerCase().endsWith('.gif');
            var size = '';
            try {
                if (t.naturalWidth !== undefined && t.naturalHeight !== undefined) {
                    size = t.naturalWidth + 'x' + t.naturalHeight;
                }
            } catch(_) {}
            var display = src;
            try { var u = new URL(src); display = u.origin + u.pathname; } catch(_) {
                display = src.replace(/[?#].*$/, '');
            }
            if (display.length > 200) display = display.slice(0, 197) + '...';
            mlog('loaded <' + tag + '> src=' + JSON.stringify(display) +
                 ' isGif=' + isGif + (size ? ' size=' + size : '') +
                 ' v=' + APP_VERSION);
        } catch(_) {}
    }

    // Log successful image loads
    try {
        document.addEventListener('load', function(e) {
            try {
                var t = e.target;
                if (t instanceof HTMLImageElement || t instanceof HTMLVideoElement || t instanceof HTMLAudioElement) {
                    logMediaLoad(t);
                }
            } catch(_) {}
        }, true);
        mlog('load listener registered v=' + APP_VERSION);
    } catch(e) {
        mlog('load listener FAILED: ' + (e && e.message ? e.message : String(e)));
    }

    // Also observe dynamically inserted media via MutationObserver
    try {
        var mo = new MutationObserver(function(mutations) {
            mutations.forEach(function(mutation) {
                mutation.addedNodes.forEach(function(node) {
                    if (node instanceof HTMLImageElement) {
                        if (node.complete && node.naturalWidth > 0) logMediaLoad(node);
                    } else if (node instanceof HTMLVideoElement) {
                        if (node.readyState >= 1) logMediaLoad(node);
                    } else if (node.nodeType === 1) {
                        // Element node — check children
                        var imgs = node.querySelectorAll ? node.querySelectorAll('img, video, audio') : [];
                        imgs.forEach(function(img) {
                            if (img instanceof HTMLImageElement && img.complete && img.naturalWidth > 0) logMediaLoad(img);
                            else if (img instanceof HTMLVideoElement && img.readyState >= 1) logMediaLoad(img);
                        });
                    }
                });
            });
        });
        mo.observe(document, { childList: true, subtree: true });
        mlog('MutationObserver registered v=' + APP_VERSION);
    } catch(e) {
        mlog('MutationObserver FAILED: ' + (e && e.message ? e.message : String(e)));
    }
})();
"#
);

/// Drag & drop event logger — helps diagnose attachment upload issues.
/// Logs dragenter/dragover/drop events including file count and types.
const DRAG_DROP_LOGGER_SCRIPT: &str = concat!(
    r#"
(function() {
    var APP_VERSION = ""#,
    env!("CARGO_PKG_VERSION"),
    r#"";

    function dlog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[DragDropJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    var _lastDragEnter = 0;

    document.addEventListener('dragenter', function(e) {
        try {
            // CRITICAL: preventDefault + dropEffect required for drop to fire.
            // Without this the browser suppresses the drop event entirely.
            e.preventDefault();
            if (e.dataTransfer) e.dataTransfer.dropEffect = 'copy';
            var files = e.dataTransfer ? e.dataTransfer.files.length : 0;
            var types = e.dataTransfer ? (e.dataTransfer.types || []).join(',') : 'n/a';
            _lastDragEnter = Date.now();
            dlog('dragenter files=' + files + ' types=' + types + ' target=' + (e.target && e.target.tagName ? e.target.tagName : 'none'));
        } catch(_) {}
    }, true);

    document.addEventListener('dragover', function(e) {
        try {
            // CRITICAL: preventDefault must be called on every dragover
            // so the drop event fires.  This is a WebKit/macOS requirement.
            e.preventDefault();
            if (e.dataTransfer) e.dataTransfer.dropEffect = 'copy';
            // Throttle: log at most once per second
            if (Date.now() - _lastDragEnter < 1000) return;
            _lastDragEnter = Date.now();
            var files = e.dataTransfer ? e.dataTransfer.files.length : 0;
            var items = e.dataTransfer ? (e.dataTransfer.items ? e.dataTransfer.items.length : 0) : 0;
            dlog('dragover files=' + files + ' items=' + items);
        } catch(_) {}
    }, true);

    document.addEventListener('drop', function(e) {
        try {
            // preventDefault is REQUIRED for the browser to treat this as a drop
            // target (otherwise it opens the file in the window).  We do NOT call
            // stopPropagation() — Messenger's own drop listener needs the event.
            e.preventDefault();
            var files = [];
            if (e.dataTransfer && e.dataTransfer.files) {
                for (var i = 0; i < e.dataTransfer.files.length; i++) {
                    var f = e.dataTransfer.files[i];
                    files.push(f.name + '(' + f.type + ',' + f.size + ')');
                }
            }
            dlog('drop files=[' + files.join('; ') + '] target=' + (e.target && e.target.tagName ? e.target.tagName : 'none'));
        } catch(err) {
            dlog('drop ERROR: ' + (err && err.message ? err.message : String(err)));
        }
    }, true);

    // Log paste events (alternative way to attach images on some platforms).
    // This is the single per-paste logging path; FileTrap no longer duplicates it.
    document.addEventListener('paste', function(e) {
        try {
            var items = [];
            if (e.clipboardData && e.clipboardData.items) {
                for (var i = 0; i < e.clipboardData.items.length; i++) {
                    var item = e.clipboardData.items[i];
                    items.push(item.type + (item.kind ? '/' + item.kind : ''));
                }
            }
            dlog('paste items=[' + items.join('; ') + '] target=' + (e.target && e.target.tagName ? e.target.tagName : 'none'));
        } catch(err) {
            dlog('paste ERROR: ' + (err && err.message ? err.message : String(err)));
        }
    }, true);

    // Note: a Rust-driven `__messengerx_handleDroppedFiles` bridge that fetched
    // dropped files through the asset protocol was removed — no Rust code ever
    // invoked it and `assetProtocol.scope` is empty (all asset fetches would
    // have failed with 403 anyway). File drops now go straight to the WebView
    // as native HTML5 drag-and-drop via `.disable_drag_drop_handler()`.
    // Paste events are logged once per event here; FileTrap no longer duplicates them.

    dlog('listeners registered v=' + APP_VERSION);
})();
"#
);

/// GIF-specific debug logger — watches for GIF elements that fail to animate or
/// show the "sorry you're having trouble playing this video" fallback banner.
const GIF_DEBUG_SCRIPT: &str = concat!(
    r#"
(function() {
    var APP_VERSION = ""#,
    env!("CARGO_PKG_VERSION"),
    r#"";

    function glog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[GifDebugJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    function isGifElement(el) {
        try {
            if (el instanceof HTMLImageElement) {
                var src = el.src || el.currentSrc || '';
                if (src.toLowerCase().endsWith('.gif')) return true;
                // Facebook sometimes serves GIFs as webp with gif content
                if (src.indexOf('.gif?') >= 0) return true;
            }
            if (el instanceof HTMLVideoElement) {
                var src = el.src || el.currentSrc || '';
                if (src.toLowerCase().endsWith('.gif')) return true;
                // Check poster
                if (el.poster && el.poster.toLowerCase().indexOf('.gif') >= 0) return true;
            }
        } catch(_) {}
        return false;
    }

    function checkGifState() {
        try {
            var gifs = document.querySelectorAll('img, video');
            var gifCount = 0;
            var brokenCount = 0;
            gifs.forEach(function(el) {
                if (!isGifElement(el)) return;
                gifCount++;
                var broken = false;
                try {
                    if (el instanceof HTMLImageElement) {
                        // Broken if complete but zero size
                        if (el.complete && (el.naturalWidth === 0 || el.naturalHeight === 0)) {
                            broken = true;
                        }
                        // Or if parent contains error text
                        var parent = el.parentElement;
                        if (parent && parent.textContent && parent.textContent.toLowerCase().indexOf('sorry') >= 0) {
                            broken = true;
                        }
                    } else if (el instanceof HTMLVideoElement) {
                        // Check for error state
                        if (el.error && el.error.code !== 0) broken = true;
                        // Check for the "sorry" banner
                        var rect = el.getBoundingClientRect();
                        if (rect.width > 0 && rect.height > 0) {
                            // Video element visible but not playing
                            if (el.paused && el.readyState < 2 && el.networkState === 3) {
                                broken = true;
                            }
                        }
                    }
                } catch(_) {}
                if (broken) {
                    brokenCount++;
                    var src = el.src || el.currentSrc || '(no-src)';
                    try { var u = new URL(src); src = u.origin + u.pathname; } catch(_) { src = src.replace(/[?#].*$/, ''); }
                    if (src.length > 200) src = src.slice(0, 197) + '...';
                    glog('broken gif detected src=' + JSON.stringify(src) +
                         ' tag=' + (el.tagName ? el.tagName.toLowerCase() : 'unknown') +
                         ' complete=' + el.complete +
                         ' naturalWidth=' + (el.naturalWidth || 0));
                }
            });
            if (gifCount > 0) {
                glog('gif scan complete total=' + gifCount + ' broken=' + brokenCount);
            }
        } catch(e) {
            glog('scan ERROR: ' + (e && e.message ? e.message : String(e)));
        }
    }

    // Run scan periodically
    setInterval(checkGifState, 5000);
    glog('GIF scanner registered v=' + APP_VERSION);
})();
"#
);

/// Console error logger — captures window.onerror and console.error calls.
/// Promise rejections remain covered by `DIAGNOSTIC_TELEMETRY_SCRIPT`; adding a
/// second handler that inspects rejection stacks crashes WKWebView on E2EE pages.
const CONSOLE_ERROR_LOGGER_SCRIPT: &str = concat!(
    r#"
(function() {
    var APP_VERSION = ""#,
    env!("CARGO_PKG_VERSION"),
    r#"";

    function clog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[ConsoleJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    var _errorDedup = new Set();
    function dedupKey(msg, url, line) {
        return (msg || '') + '|' + (url || '') + '|' + (line || 0);
    }

    // window.onerror — catches uncaught JS exceptions
    var _origOnError = window.onerror;
    window.onerror = function(msg, url, line, col, err) {
        try {
            var key = dedupKey(String(msg), url, line);
            if (_errorDedup.has(key)) return;
            _errorDedup.add(key);
            if (_errorDedup.size > 100) { _errorDedup.clear(); } // prevent unbounded growth
            var stack = '';
            try { stack = err && err.stack ? err.stack.split('\n').slice(0,3).join(' || ') : ''; } catch(_) {}
            clog('onerror msg=' + JSON.stringify(String(msg).slice(0,200)) +
                 ' url=' + JSON.stringify(String(url||'').slice(0,200)) +
                 ' line=' + line + ' col=' + col +
                 (stack ? ' stack=' + JSON.stringify(stack.slice(0,300)) : ''));
        } catch(_) {}
        if (typeof _origOnError === 'function') return _origOnError.apply(this, arguments);
        return false;
    };

    // Intercept console.error — Messenger logs many internal errors here
    var _origConsoleError = console.error;
    console.error = function() {
        try {
            var args = Array.prototype.slice.call(arguments);
            var msg = args.map(function(a) {
                try { return String(a); } catch(_) { return '[unstringable]'; }
            }).join(' ');
            // Throttle: only log if different from last 50ms
            if (!console._lastErr || Date.now() - console._lastErr.t > 50 || console._lastErr.msg !== msg) {
                console._lastErr = { t: Date.now(), msg: msg };
                clog('console.error: ' + msg.slice(0,400));
            }
        } catch(_) {}
        return _origConsoleError.apply(this, arguments);
    };

    clog('Console error logger registered v=' + APP_VERSION);
})();
"#
);

/// Network logger — intercepts fetch() and XMLHttpRequest to log all network
/// requests including media fetches. This catches failures that don't produce
/// DOM errors (e.g. 403/404 on CDN, CORS issues, timeouts).
const NETWORK_LOGGER_SCRIPT: &str = concat!(
    r#"
(function() {
    var APP_VERSION = ""#,
    env!("CARGO_PKG_VERSION"),
    r#"";

    function nlog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[NetworkJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    var _requestId = 0;
    var _pending = new Map();

    function shouldLogUrl(url) {
        // Log media URLs and Messenger API calls; skip analytics/beacons
        var s = String(url || '');
        return s.indexOf('.gif') >= 0 || s.indexOf('.png') >= 0 || s.indexOf('.jpg') >= 0 ||
               s.indexOf('.jpeg') >= 0 || s.indexOf('.mp4') >= 0 || s.indexOf('.webm') >= 0 ||
               s.indexOf('fbcdn.net') >= 0 || s.indexOf('messenger.com') >= 0 ||
               s.indexOf('facebook.com') >= 0;
    }

    function sanitizeUrl(url) {
        try { var u = new URL(url); return u.origin + u.pathname; } catch(_) {
            return String(url).replace(/[?#].*$/, '').slice(0, 200);
        }
    }

    // Intercept fetch()
    var _origFetch = window.fetch;
    window.fetch = function(url, options) {
        var id = ++_requestId;
        var start = performance.now();
        var urlStr = String(url || '');
        var method = (options && options.method) || 'GET';
        var logThis = shouldLogUrl(urlStr);

        if (logThis) {
            nlog('fetch start id=' + id + ' method=' + method + ' url=' + JSON.stringify(sanitizeUrl(urlStr)));
        }

        return _origFetch.apply(this, arguments).then(function(response) {
            if (logThis) {
                var ms = Math.round(performance.now() - start);
                nlog('fetch end id=' + id + ' status=' + response.status + ' ms=' + ms +
                     ' type=' + (response.headers.get('content-type') || 'unknown').split(';')[0]);
            }
            return response;
        }).catch(function(err) {
            if (logThis) {
                var ms = Math.round(performance.now() - start);
                nlog('fetch ERROR id=' + id + ' ms=' + ms + ' err=' + String(err).slice(0,200));
            }
            throw err;
        });
    };

    // Intercept XMLHttpRequest
    var _origXHROpen = XMLHttpRequest.prototype.open;
    var _origXHRSend = XMLHttpRequest.prototype.send;

    XMLHttpRequest.prototype.open = function(method, url) {
        this._netLogId = ++_requestId;
        this._netLogUrl = String(url || '');
        this._netLogMethod = method;
        this._netLogShould = shouldLogUrl(this._netLogUrl);
        return _origXHROpen.apply(this, arguments);
    };

    XMLHttpRequest.prototype.send = function() {
        var self = this;
        if (self._netLogShould) {
            // Freeze this request's metadata — the per-send loadend handler
            // below logs from these locals, never from mutable instance
            // fields, so a superseded (aborted) loadend can never report the
            // next request's id/url/status.
            var startedAt = performance.now();
            var reqId = self._netLogId;
            var reqUrl = String(self._netLogUrl || '');
            var reqMethod = String(self._netLogMethod || '');
            nlog('xhr start id=' + reqId + ' method=' + reqMethod +
                 ' url=' + JSON.stringify(sanitizeUrl(reqUrl)));

            // Replace any previous per-send handler with this request's own.
            // Re-installing keeps exactly one loadend attached per XHR
            // (no accumulation), and the previous handler is detached before
            // the new request starts. Their handler is replaced on every
            // send to fix mis-attribution after open() aborts an in-flight
            // request: the old listener saw equal snapshot ids and could log
            // the new request's metadata for the old event.
            if (self._netLogLoadendHandler) {
                self.removeEventListener('loadend', self._netLogLoadendHandler);
            }
            var handler = function() {
                var ms = Math.round(performance.now() - startedAt);
                var ct = '';
                try { ct = self.getResponseHeader('content-type') || ''; ct = ct.split(';')[0]; } catch(_) {}
                nlog('xhr end id=' + reqId + ' status=' + self.status + ' ms=' + ms +
                     ' type=' + ct);
            };
            self.addEventListener('loadend', handler);
            self._netLogLoadendHandler = handler;
        }

        return _origXHRSend.apply(this, arguments);
    };

    nlog('Network logger registered v=' + APP_VERSION);
})();
"#
);

/// WebSocket logger — logs connect/disconnect and message counts. Messenger
/// uses WebSocket for real-time messaging; disconnections can cause attachment
/// sync issues (uploaded files not appearing, stuck "sending" state).
const WEBSOCKET_LOGGER_SCRIPT: &str = concat!(
    r#"
(function() {
    var APP_VERSION = ""#,
    env!("CARGO_PKG_VERSION"),
    r#"";

    function wlog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[WebSocketJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    var _origWebSocket = window.WebSocket;
    // Named wrapper function (not a class): keeping the original prototype
    // identity is what anti-detection really requires:
    //  · `window.WebSocket.prototype === WebSocket.prototype` (the native one)
    //  · `window.WebSocket.name === 'WebSocket'`
    //  · `new WebSocket(...).constructor === native WebSocket` (via the shared prototype)
    // A subclass has its own fresh prototype object, which would break the
    // prototype-identity contract even though constructor.name looks fine.
    var _origWsSend = _origWebSocket.prototype.send;
    var _origWsAddEventListener = _origWebSocket.prototype.addEventListener;
    window.WebSocket = function WebSocket(url, protocols) {
        // Mirror the native constructor contract: calling the constructor
        // without `new` must raise the same TypeError instead of silently
        // returning a socket.
        if (!new.target) {
            throw new TypeError("Failed to construct 'WebSocket': Please use the 'new' operator, this DOM object constructor cannot be called as a function.");
        }
        var ws = protocols ? new _origWebSocket(url, protocols) : new _origWebSocket(url);
        var wsUrl = String(url || '');
        var id = Math.random().toString(36).slice(2, 8);
        var openTime = 0;
        var msgCount = 0;

        wlog('WS created id=' + id + ' url=' + JSON.stringify(wsUrl.slice(0, 200)));

        ws.addEventListener('open', function() {
            openTime = Date.now();
            wlog('WS open id=' + id);
        });

        ws.addEventListener('close', function(e) {
            var duration = openTime ? (Date.now() - openTime) + 'ms' : 'N/A';
            wlog('WS close id=' + id + ' code=' + e.code + ' reason=' + JSON.stringify(e.reason||'').slice(0,100) + ' duration=' + duration);
        });

        ws.addEventListener('error', function(e) {
            wlog('WS error id=' + id);
        });

        // Count messages (but don't log content for privacy)
        ws.send = function(data) {
            msgCount++;
            if (msgCount <= 3 || msgCount % 50 === 0) {
                var size = typeof data === 'string' ? data.length : (data && data.byteLength ? data.byteLength : 0);
                wlog('WS send id=' + id + ' msg#' + msgCount + ' size=' + size);
            }
            return _origWsSend.apply(this, arguments);
        };

        ws.addEventListener = function(type, handler, options) {
            if (type === 'message') {
                var wrapped = function(e) {
                    msgCount++;
                    if (msgCount <= 3 || msgCount % 50 === 0) {
                        var size = typeof e.data === 'string' ? e.data.length : (e.data && e.data.byteLength ? e.data.byteLength : 0);
                        wlog('WS recv id=' + id + ' msg#' + msgCount + ' size=' + size);
                    }
                    return handler.apply(this, arguments);
                };
                return _origWsAddEventListener.call(this, type, wrapped, options);
            }
            return _origWsAddEventListener.apply(this, arguments);
        };

        return ws;
    };
    // Share the native prototype object so `WebSocket.prototype` identity
    // checks (`window.WebSocket.prototype === WebSocket.prototype` captured by
    // earlier scripts) still pass.
    window.WebSocket.prototype = _origWebSocket.prototype;
    // Inherit the native constructor chain so static constants
    // (CONNECTING/OPEN/CLOSING/CLOSED) and any later-added statics resolve
    // through the normal prototype chain instead of reading as undefined.
    window.WebSocket.__proto__ = _origWebSocket;

    wlog('WebSocket logger registered v=' + APP_VERSION);
})();
"#
);

/// Performance and memory logger — periodically logs JS heap size, DOM node
/// count, and event listener count. Helps diagnose memory leaks that cause
/// attachment failures after long sessions ("restart fixes it" pattern).
const PERFORMANCE_LOGGER_SCRIPT: &str = concat!(
    r#"
(function() {
    var APP_VERSION = ""#,
    env!("CARGO_PKG_VERSION"),
    r#"";

    function plog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[PerfJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    var _lastMemory = 0;

    function logPerformanceSnapshot() {
        try {
            var mem = performance.memory;
            var heapUsed = mem ? Math.round(mem.usedJSHeapSize / 1048576) : 0;
            var heapTotal = mem ? Math.round(mem.totalJSHeapSize / 1048576) : 0;
            var heapLimit = mem ? Math.round(mem.jsHeapSizeLimit / 1048576) : 0;

            // DOM node count
            var nodes = document.querySelectorAll('*').length;

            // Count img/video elements
            var imgs = document.querySelectorAll('img').length;
            var videos = document.querySelectorAll('video').length;
            var canvases = document.querySelectorAll('canvas').length;

            // Memory delta (MB)
            var delta = heapUsed - _lastMemory;
            _lastMemory = heapUsed;

            plog('heap=' + heapUsed + 'MB/' + heapTotal + 'MB limit=' + heapLimit +
                 'MB nodes=' + nodes + ' imgs=' + imgs + ' videos=' + videos +
                 ' canvases=' + canvases + ' delta=' + delta + 'MB');
        } catch(e) {
            plog('snapshot ERROR: ' + (e && e.message ? e.message : String(e)));
        }
    }

    // Log immediately, then every 30 seconds
    setTimeout(logPerformanceSnapshot, 5000);
    setInterval(logPerformanceSnapshot, 30000);

    // Also log when memory pressure might be happening
    if (window.performance && window.performance.memory) {
        setInterval(function() {
            var used = performance.memory.usedJSHeapSize;
            var limit = performance.memory.jsHeapSizeLimit;
            if (used > limit * 0.85) {
                plog('WARNING heap usage=' + Math.round(used/1048576) + 'MB exceeds 85% of limit');
            }
        }, 10000);
    }

    plog('Performance logger registered v=' + APP_VERSION);
})();
"#
);

/// JavaScript snippet that triggers snapshot capture and forwards the HTML to
/// Rust via `invoke('save_snapshot', …)`.  Called from the Rust snapshot timer.
///
/// Guards against offline/error states: only snapshots when the browser reports
/// online **and** the page is actually on `messenger.com` (prevents overwriting
/// a good snapshot with an error page or offline-degraded DOM).
const SNAPSHOT_TRIGGER_SCRIPT: &str = r#"
(function() {
    try {
        if (!navigator.onLine) return;
        var url = window.location.href;
        if (url.indexOf('messenger.com') === -1) return;
        // Serialize a clone without injected preview cards/thumbnails and
        // restore fallback anchors hidden for them so cached snapshots stay
        // small and do not persist inline data: images.
        var root = document.documentElement.cloneNode(true);
        var cards = root.querySelectorAll('[data-mx-link-preview]');
        for (var i = 0; i < cards.length; i++) {
            if (cards[i].parentElement) cards[i].parentElement.removeChild(cards[i]);
        }
        var style = root.querySelector('#mx-link-preview-style');
        if (style && style.parentElement) style.parentElement.removeChild(style);
        var hidden = root.querySelectorAll('[data-mx-lp-hidden="1"]');
        for (var j = 0; j < hidden.length; j++) {
            hidden[j].removeAttribute('data-mx-lp-hidden');
            hidden[j].style.display = '';
        }
        var html = root.outerHTML;
        window.__TAURI__.core.invoke('save_snapshot', { html: html, url: url })
            .catch(function() {});
    } catch(e) { console.error('[MessengerX] Failed to save snapshot:', e); }
})();
"#;

/// JavaScript snippet injected via `eval()` during logout.  Performs a
/// best-effort client-side clear of JS-accessible cookies (including
/// subdomain and path variants), localStorage, and sessionStorage, then
/// navigates to `https://www.messenger.com`.
///
/// **Limitations** — This cannot remove `HttpOnly` cookies (commonly used
/// for auth tokens) and only affects cookies for the *current* origin.
/// A full session drop may require a server-side logout flow in addition
/// to this client-side clear.
///
/// * Cookie names are trimmed after splitting on `;`.
/// * Empty cookie names are skipped (guards against `document.cookie === ''`).
/// * Cookie expiry uses RFC1123 GMT format for cross-WebView compatibility.
/// * The `while` loop stops before the TLD (`hostParts.length > 1`).
/// * Path clearing includes the current pathname and all parent prefixes
///   (e.g. `/messages/t/123`, `/messages/t`, `/messages`, `/`).
/// * Any storage error is caught so the redirect always runs in `finally`.
const LOGOUT_CLEAR_SCRIPT: &str = r#"
(function() {
    try {
        var pathSegments = window.location.pathname.split('/').filter(Boolean);
        document.cookie.split(';').forEach(function(c) {
            var eq = c.indexOf('=');
            var name = (eq > -1 ? c.substring(0, eq) : c).trim();
            if (!name) return;
            var hostParts = window.location.hostname.split('.');
            while (hostParts.length > 1) {
                var domain = hostParts.join('.');
                // Clear for root path and all parent path prefixes
                // (both with and without trailing slash, since they are
                // distinct cookie identities).
                for (var i = pathSegments.length; i >= 0; i--) {
                    var p = '/' + pathSegments.slice(0, i).join('/');
                    document.cookie = name + '=;expires=Thu, 01 Jan 1970 00:00:00 GMT;path=' + p + ';domain=' + domain;
                    document.cookie = name + '=;expires=Thu, 01 Jan 1970 00:00:00 GMT;path=' + p + ';domain=.' + domain;
                    if (i > 0) {
                        var pSlash = p + '/';
                        document.cookie = name + '=;expires=Thu, 01 Jan 1970 00:00:00 GMT;path=' + pSlash + ';domain=' + domain;
                        document.cookie = name + '=;expires=Thu, 01 Jan 1970 00:00:00 GMT;path=' + pSlash + ';domain=.' + domain;
                    }
                }
                hostParts.shift();
            }
            // Current origin (no domain attribute).
            for (var i = pathSegments.length; i >= 0; i--) {
                var p = '/' + pathSegments.slice(0, i).join('/');
                document.cookie = name + '=;expires=Thu, 01 Jan 1970 00:00:00 GMT;path=' + p;
                if (i > 0) {
                    document.cookie = name + '=;expires=Thu, 01 Jan 1970 00:00:00 GMT;path=' + p + '/';
                }
            }
        });
    } catch (e) {
        console.error('[MessengerX] Logout cookie clear failed:', e);
    } finally {
        try { localStorage.clear(); } catch (e) {
            console.error('[MessengerX] Logout localStorage clear failed:', e);
        }
        try { sessionStorage.clear(); } catch (e) {
            console.error('[MessengerX] Logout sessionStorage clear failed:', e);
        }
        try { sessionStorage.setItem('__mx_appearance', 'system'); } catch (e) {
            console.error('[MessengerX] Logout appearance reset failed:', e);
        }
        window.location.href = 'https://www.messenger.com';
    }
})();
"#;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Linux-only: Visibility API shim
// ---------------------------------------------------------------------------
/// On WebKitGTK (Linux) `document.visibilityState` stays `'visible'` even when
/// the window is minimised or obscured, because GTK widget visibility is not
/// coupled to window iconification.  As a result, Messenger never fires
/// `new Notification()` – it assumes the user is watching the UI.
///
/// This script overrides the Visibility API and `document.hasFocus()` with a
/// flag that Rust controls via `window.__messengerx_set_visible(bool)`.
/// Two Rust-side paths drive the flag at runtime (see section 4d of
/// `setup_webview`):
///
/// * **`WindowEvent::Focused`** – fast path, works on most WMs (GNOME/Mutter,
///   KDE/KWin) that emit a focus-lost event when the window is iconified.
/// * **`is_minimized()` poll** – 500 ms background thread that catches WMs
///   (e.g. Linux Mint/Muffin) that do NOT emit a `Focused(false)` event on
///   iconification.  The setter is idempotent, so double-calling is harmless.
///
/// The setter also dispatches synthetic `focus` / `blur` events alongside
/// `visibilitychange` because Messenger's notification gate appears to consult
/// both focus and visibility signals on Linux.
///
/// On **every main-frame page load** the script also calls `get_window_focused`
/// via the Tauri IPC bridge to immediately resync `_hidden` from the actual OS
/// window state. This is necessary because `initialization_script` runs on
/// every navigation (not just the first load), so baking a startup preference
/// into the initial value would corrupt the flag after any re-navigation (e.g.
/// a logout that loads the login page) when the window is already focused.

/// Poll interval (ms) for the Linux background thread that derives Messenger's
/// effective visibility from `is_focused()` + `is_minimized()`.
/// 500 ms gives a worst-case detection latency that is imperceptible to users
/// while keeping CPU overhead negligible (two Tauri window-state queries per
/// half-second).
#[cfg(target_os = "linux")]
const WINDOW_STATE_POLL_INTERVAL_MS: u64 = 500;

#[cfg(target_os = "linux")]
const VISIBILITY_OVERRIDE_SCRIPT: &str = r#"(function() {
    var _hidden = false;

    function jlog(msg) {
        try {
            window.__TAURI__.core.invoke('js_log', { message: '[VisibilityJS] ' + msg })
                .catch(function() {});
        } catch(_) {}
    }

    function dispatchFocusChange(visible) {
        var type = visible ? 'focus' : 'blur';
        window.dispatchEvent(new Event(type));
        document.dispatchEvent(new Event(type));
    }

    function setVisible(visible, source) {
        source = source || 'unknown';
        if (_hidden === !visible) {
            jlog('setVisible no-op: source=' + source + ' visible=' + String(visible));
            return;
        }
        _hidden = !visible;
        jlog(
            'setVisible changed: source=' + source +
            ' visible=' + String(visible) +
            ' hidden=' + String(_hidden)
        );
        document.dispatchEvent(new Event('visibilitychange'));
        dispatchFocusChange(visible);
    }

    Object.defineProperty(document, 'visibilityState', {
        get: function() { return _hidden ? 'hidden' : 'visible'; },
        configurable: true
    });
    Object.defineProperty(document, 'hidden', {
        get: function() { return _hidden; },
        configurable: true
    });

    try {
        Object.defineProperty(document, 'hasFocus', {
            value: function() { return !_hidden; },
            configurable: true
        });
    } catch(_) {
        document.hasFocus = function() { return !_hidden; };
    }

    window.__messengerx_set_visible = setVisible;

    // Fix 3 (Linux IPC): wrap the top-level window.__TAURI__ access in try/catch.
    //
    // On VMware / AppImage / EGL-degraded WebKitGTK (Linux), window.__TAURI__ can
    // be undefined even though initialization_scripts normally inject the Tauri IPC
    // binding unconditionally.  Without this guard the bare property access at the
    // top level of the IIFE throws a TypeError that silently aborts the script —
    // preventing the "visibility override installed" log line and potentially leaving
    // Messenger with a permanently-wrong visibilityState after a re-navigation.
    //
    // The .catch() already handles async failures; this try/catch handles the
    // synchronous case where window.__TAURI__ itself (or .core) is undefined.
    try {
        window.__TAURI__.core.invoke('get_window_focused')
            .then(function(focused) {
                jlog('initial get_window_focused=' + String(focused));
                setVisible(focused, 'ipc-resync');
            })
            .catch(function(e) {
                jlog('get_window_focused IPC rejected: ' + String(e));
            });
    } catch(e) {
        // IPC not yet available (window.__TAURI__ undefined or .core missing).
        // The flag stays at its conservative default (_hidden=false → visible),
        // which is the safer fallback: Messenger will attempt notifications rather
        // than silently suppressing them.  The Rust-side WindowEvent::Focused handler
        // and the is_minimized() poll thread will update the flag via
        // window.__messengerx_set_visible() once IPC becomes available.
        jlog('get_window_focused sync error (IPC unavailable at init): ' + String(e));
    }

    jlog('visibility override installed');
})();"#;

/// Linux: suppress the GNOME MPRIS "Now Playing" media-player widget.
///
/// WebKitGTK implements the W3C Media Session API and automatically
/// publishes any `navigator.mediaSession.metadata` (title, artist, …) to
/// D-Bus via its MPRIS interface.  GNOME Shell subscribes to this interface
/// and displays a media-player control widget in the notification shade that
/// shows Messenger conversation titles / contact names.
///
/// This script replaces `navigator.mediaSession` with a no-op proxy at
/// document-start, before Messenger's scripts run.  The replacement is
/// API-compatible (all properties and methods exist) so Messenger does not
/// throw errors — it simply cannot propagate metadata to D-Bus.
///
/// Override strategy (belt-and-suspenders):
///   1. Define a frozen no-op object as the replacement.
///   2. Try `Object.defineProperty` on `Navigator.prototype` first —
///      in WebKitGTK the attribute is defined on the prototype, so this
///      intercepts all `navigator.mediaSession` accesses immediately.
///      Using `configurable: false` prevents page code from re-overriding.
///   3. Fall back to the `navigator` instance if the prototype override
///      throws (e.g. already non-configurable on the prototype).
///   4. Log a console.warn if both paths fail so future debugging is easier.
///
/// Audio and video calls are unaffected: WebRTC / Web Audio API handle the
/// actual media routing and do not go through MediaSession.
#[cfg(target_os = "linux")]
const MEDIA_SESSION_SUPPRESS_SCRIPT: &str = r#"(function() {
    'use strict';
    var _noop = Object.freeze({
        metadata: null,
        playbackState: 'none',
        setActionHandler: function() {},
        setPositionState: function() {},
        setCameraActive: function() {},
        setMicrophoneActive: function() {},
    });
    var _descriptor = {
        get: function() { return _noop; },
        set: function() { /* drop assignment — prevent re-override by page code */ },
        configurable: false,
        enumerable: false,
    };
    var _overridden = false;
    // Strategy 1: override on the prototype (preferred — covers all instances).
    try {
        Object.defineProperty(Navigator.prototype, 'mediaSession', _descriptor);
        _overridden = true;
    } catch (_protoErr) {
        // Prototype override failed; fall through to instance override.
    }
    // Strategy 2: override on the navigator instance as a fallback.
    if (!_overridden) {
        try {
            Object.defineProperty(navigator, 'mediaSession', _descriptor);
            _overridden = true;
        } catch (_instanceErr) {
            // Both overrides failed.
        }
    }
    if (!_overridden) {
        // eslint-disable-next-line no-console
        console.warn('[MX] mediaSession override failed — GNOME MPRIS widget may still appear');
    }
})();"#;

/// Persists the current Unix timestamp (seconds) as `last_update_check_secs`
/// in the user's settings file.
///
/// Called after every update check (manual or automatic) so that the
/// 30-day automatic-check window is correctly tracked.
fn save_check_timestamp(handle: &tauri::AppHandle) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut s = services::auth::load_settings(handle).unwrap_or_default();
    s.last_update_check_secs = Some(now);
    let _ = services::auth::save_settings(handle, &s);
}

/// Linux/AppImage startup guard:
/// prefer local/in-process backends that avoid common host integration issues,
/// while still allowing bundled GIO modules (such as glib-networking's TLS
/// backend) to load normally inside the AppImage.
#[cfg(target_os = "linux")]
const LINUX_APPIMAGE_ENV_OVERRIDES: &[(&str, &str)] = &[
    // Skip GVFS (host module) and use plain local file backend.
    ("GIO_USE_VFS", "local"),
    // Avoid loading host dconf backend when bundled GLib is older/newer.
    ("GSETTINGS_BACKEND", "memory"),
    // Force GTK3's built-in file chooser instead of the XDG Desktop Portal.
    // Without this, WebKitGTK on Wayland inside an AppImage uses the portal
    // (`org.freedesktop.portal.FileChooser`), which rejects requests from
    // AppImages that have no portal access → `<input type="file">` silently
    // fails and no file picker appears (Issue #27 Bug B).
    ("GTK_USE_PORTAL", "0"),
];

#[cfg(target_os = "linux")]
fn configure_linux_runtime_env() {
    let is_appimage =
        std::env::var_os("APPIMAGE").is_some() || std::env::var_os("APPDIR").is_some();
    if !is_appimage {
        return;
    }

    for (key, value) in LINUX_APPIMAGE_ENV_OVERRIDES {
        // Respect an explicit user/system override (e.g. launch script) while
        // still applying safe defaults for untouched environments.
        if std::env::var_os(key).is_none() {
            std::env::set_var(key, value);
        }
    }
}

// ---------------------------------------------------------------------------
// Public helper: macOS notification dispatch from inside .app bundle
// (used by the CLI `--notify` path in main.rs)
// ---------------------------------------------------------------------------

/// Dispatch a native notification using `UNUserNotificationCenter`.
///
/// This is a **macOS-only** public entry-point intended for the CLI helper mode
/// (`messengerx --notify <title> <body> [silent]`) where the binary runs inside
/// the debug `.app` bundle and therefore has a valid bundle context.
///
/// It calls `services::notification::dispatch_bundle_notification` directly —
/// **without** going through the osascript / subprocess delegation paths — so
/// the helper process does not recursively spawn itself.
///
/// # Errors
/// Returns `Err` if `UNUserNotificationCenter` initialisation fails or the
/// enqueue call returns an error.
#[cfg(target_os = "macos")]
pub fn dispatch_notification_from_bundle(
    title: &str,
    body: &str,
    silent: bool,
) -> Result<(), String> {
    services::notification::dispatch_bundle_notification(title, body, silent)
}

// ---------------------------------------------------------------------------
// Application entry point
// ---------------------------------------------------------------------------

/// Returns `true` when the GStreamer plugins required by WebKitGTK for
/// video/GIF/audio playback are available on the host system.
///
/// Uses the full path to `gst-inspect-1.0` because AppImage overrides PATH
/// and may not see the host-installed binary.
#[cfg(target_os = "linux")]
fn has_gstreamer_codecs() -> bool {
    // Try to locate gst-inspect-1.0 on the host system.
    let gst_inspect = ["/usr/bin/gst-inspect-1.0", "/usr/local/bin/gst-inspect-1.0"]
        .iter()
        .find(|p| std::path::Path::new(p).exists())
        .map(|s| s.to_string())
        .or_else(|| {
            // Fallback: try via `which` using the host's shell (AppImage
            // sometimes strips PATH, so expand it explicitly).
            std::process::Command::new("sh")
                .arg("-c")
                .arg("PATH=/usr/bin:/usr/local/bin:/bin:$PATH which gst-inspect-1.0 2>/dev/null")
                .output()
                .ok()
                .and_then(|out| {
                    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if path.is_empty() {
                        None
                    } else {
                        Some(path)
                    }
                })
        });

    let Some(gst_inspect) = gst_inspect else {
        log::debug!(
            "[MessengerX][Env][Linux] has_gstreamer_codecs=false (gst-inspect-1.0 not found)"
        );
        return false;
    };

    let ok = std::process::Command::new(&gst_inspect)
        .arg("libav")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
        && std::process::Command::new(&gst_inspect)
            .arg("vp8dec")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        && std::process::Command::new(&gst_inspect)
            .arg("vp9dec")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        && std::process::Command::new(&gst_inspect)
            .arg("autoaudiosink")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

    log::debug!("[MessengerX][Env][Linux] has_gstreamer_codecs={ok} (using {gst_inspect})");
    ok
}

/// Phase A diagnostic — log the runtime platform environment once at startup.
///
/// Per-platform fields:
///  - **Linux**: `XDG_SESSION_TYPE`, `WAYLAND_DISPLAY`, `XDG_CURRENT_DESKTOP`,
///    `DESKTOP_SESSION`, `DBUS_SESSION_BUS_ADDRESS`, presence of `notify-send`
///    on `$PATH`. Used to validate H2 (Wayland focus gating) and the
///    notify-send transport path.
///  - **Windows**: OS version via `cmd /c ver` and WebView2 runtime version
///    via the EdgeUpdate registry key. Used for H3/H4.
///  - **macOS**: kernel version via `uname -r`.
fn log_platform_environment() {
    // MESSENGERX_BUILD_VERSION is set by build.rs via `git describe --tags
    // --long --dirty` (e.g. "v1.5.7-3-gafc7ffe-dirty").  Falls back to
    // CARGO_PKG_VERSION when git is unavailable.
    let build_version = env!("MESSENGERX_BUILD_VERSION");
    log::info!("[MessengerX][Env] starting {build_version}");

    // Log build-time info: target arch and build profile.
    log::info!(
        "[MessengerX][Env] arch={} profile={}",
        std::env::consts::ARCH,
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );

    #[cfg(target_os = "linux")]
    {
        let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "<unset>".into());
        let wayland_display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "<unset>".into());
        let current_desktop =
            std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "<unset>".into());
        let desktop_session = std::env::var("DESKTOP_SESSION").unwrap_or_else(|_| "<unset>".into());
        let dbus_addr = std::env::var("DBUS_SESSION_BUS_ADDRESS")
            .map(|v| {
                let trimmed: String = v.chars().take(80).collect();
                if v.len() > 80 {
                    format!("{trimmed}…(truncated)")
                } else {
                    trimmed
                }
            })
            .unwrap_or_else(|_| "<unset>".into());
        let appimage = std::env::var("APPIMAGE").ok();
        let gtk_use_portal = std::env::var("GTK_USE_PORTAL").unwrap_or_else(|_| "<unset>".into());
        log::info!(
            "[MessengerX][Env][Linux] session_type={session_type:?} wayland_display={wayland_display:?} \
             current_desktop={current_desktop:?} desktop_session={desktop_session:?} \
             dbus_addr={dbus_addr:?} appimage={appimage:?} GTK_USE_PORTAL={gtk_use_portal:?}"
        );

        let notify_send_check = std::process::Command::new("sh")
            .arg("-c")
            .arg("command -v notify-send 2>/dev/null && notify-send --version 2>/dev/null | head -n1")
            .output();
        match notify_send_check {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                log::info!(
                    "[MessengerX][Env][Linux] notify-send probe: status={:?} stdout={stdout:?} stderr={stderr:?}",
                    out.status.code()
                );
            }
            Err(e) => {
                log::warn!("[MessengerX][Env][Linux] notify-send probe spawn failed: {e}");
            }
        }

        // Probe for GStreamer codecs — these are needed for GIF/video playback
        // in WebKitGTK.  Missing plugins produce silent failures.
        let gst_probe = std::process::Command::new("sh")
            .arg("-c")
            .arg(
                "gst-inspect-1.0 --version 2>/dev/null; echo '---'; \
                  gst-inspect-1.0 libav 2>/dev/null | head -n1; \
                  gst-inspect-1.0 vp8dec 2>/dev/null | head -n1; \
                  gst-inspect-1.0 vp9dec 2>/dev/null | head -n1; \
                  gst-inspect-1.0 h264parse 2>/dev/null | head -n1",
            )
            .output();
        match gst_probe {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                log::info!(
                    "[MessengerX][Env][Linux] gstreamer_probe stdout={stdout:?} stderr={stderr:?}"
                );
            }
            Err(e) => {
                log::debug!(
                    "[MessengerX][Env][Linux] gstreamer_probe spawn failed (non-fatal): {e}"
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let os_info = std::process::Command::new("cmd")
            .args(["/c", "ver"])
            .output();
        match os_info {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                log::info!("[MessengerX][Env][Windows] os_version={stdout:?}");
            }
            Err(e) => {
                log::warn!("[MessengerX][Env][Windows] `cmd /c ver` failed: {e}");
            }
        }
        let webview2 = std::process::Command::new("reg")
            .args([
                "query",
                "HKLM\\SOFTWARE\\WOW6432Node\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
                "/v",
                "pv",
            ])
            .output();
        if let Ok(out) = webview2 {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            log::info!("[MessengerX][Env][Windows] webview2_runtime_query={stdout:?}");
        }
        // Proxy args are logged by resolve_webview2_proxy_args() at builder
        // construction time, so no separate diagnostic is needed here.
    }

    #[cfg(target_os = "macos")]
    {
        let uname = std::process::Command::new("uname").arg("-r").output();
        if let Ok(out) = uname {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            log::info!("[MessengerX][Env][macOS] kernel={stdout:?}");
        }
    }
}

const CRASH_COUNT_RESET_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

fn crash_count_before_next_attempt(
    current_count: u32,
    stable_for: Option<std::time::Duration>,
) -> u32 {
    if stable_for.is_some_and(|duration| duration >= CRASH_COUNT_RESET_AFTER) {
        0
    } else {
        current_count
    }
}

fn is_facebook_in_app_path(path: &str) -> bool {
    path.starts_with("/groupcall/")
        || path.starts_with("/login")
        || path.starts_with("/oauth")
        || path.starts_with("/dialog/")
        || path.starts_with("/connect/")
        || path == "/two_step_verification"
        || path.starts_with("/two_step_verification/")
}

/// Resolves a Facebook/Messenger link-shim URL (`l.facebook.com/l.php?u=…` or
/// `l.messenger.com/l.php?u=…`) to the real destination, so external opening
/// follows the same tracking-stripped URL the JS click interceptor uses.
///
/// Returns `None` for anything that is not a shim URL or whose `u` parameter
/// is not an absolute `http(s)` URL.
fn resolve_facebook_shim_url(url: &url::Url) -> Option<String> {
    let host = url.host_str()?;
    if !(host == "l.facebook.com" || host == "l.messenger.com") || url.path() != "/l.php" {
        return None;
    }
    let target = url
        .query_pairs()
        .find(|(key, _)| key == "u")
        .map(|(_, value)| value.to_string())?;
    let parsed = url::Url::parse(&target).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    Some(target)
}

/// Popup policy for link-shim URLs (`l.facebook.com/l.php?u=…`,
/// `l.messenger.com/l.php?u=…`), shared by every popup entry point:
/// the main and nested `on_new_window` handlers, the blank-open
/// `open_popup` IPC command, and any future popup path.
#[derive(Debug, PartialEq)]
pub(crate) enum PopupShimDecision {
    /// Valid shim — the caller should open this destination in the system
    /// browser instead of creating a popup window.
    OpenExternal(String),
    /// Invalid shim (missing or non-http(s) `u`) — the caller must deny /
    /// drop the popup request so the unvalidated URL can never be embedded.
    Deny,
}

/// Classifies a popup URL against the link-shim policy.
///
/// Returns `None` when the URL is not a shim and the caller should continue
/// with its own allowlist.
pub(crate) fn classify_popup_shim(url: &url::Url) -> Option<PopupShimDecision> {
    let host = url.host_str()?;
    if !(host == "l.facebook.com" || host == "l.messenger.com") || url.path() != "/l.php" {
        return None;
    }

    match resolve_facebook_shim_url(url) {
        Some(real_url) => Some(PopupShimDecision::OpenExternal(real_url)),
        None => Some(PopupShimDecision::Deny),
    }
}

/// Shared popup shim-policy helper used by the `lib.rs` `on_new_window`
/// handlers and the `commands.rs` IPC-built call popup's nested
/// `on_new_window` callback. Resolves valid shims and opens the real
/// destination in the system browser, denies shims whose `u` is missing or
/// not http(s), and otherwise returns `None` so the caller continues with its
/// own allowlist.
pub(crate) fn popup_shim_decision(
    url: &url::Url,
    app_handle: &tauri::AppHandle,
) -> Option<tauri::webview::NewWindowResponse<tauri::Wry>> {
    use tauri_plugin_opener::OpenerExt;

    match classify_popup_shim(url)? {
        PopupShimDecision::OpenExternal(real_url) => {
            log::info!(
                "[MessengerX][Popup] Link shim resolved — opening real URL externally: {real_url}"
            );
            let handle = app_handle.clone();
            std::thread::spawn(move || {
                if let Err(e) = handle.opener().open_url(&real_url, None::<&str>) {
                    log::warn!("[MessengerX] Failed to open shim URL {real_url}: {e}");
                }
            });
        }
        PopupShimDecision::Deny => {
            log::warn!(
                "[MessengerX][Popup] Denying shim popup without a valid http(s) `u`: {}",
                url.as_str()
            );
        }
    }
    Some(tauri::webview::NewWindowResponse::Deny)
}

#[derive(Default)]
struct LastUrlWriteCoordinator {
    generation: std::sync::atomic::AtomicU64,
    lock: std::sync::Mutex<()>,
}

impl LastUrlWriteCoordinator {
    fn token(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn invalidate(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn is_current(&self, token: u64) -> bool {
        token == self.token()
    }
}

// ---------------------------------------------------------------------------
// Windows proxy helpers
// ---------------------------------------------------------------------------

/// Reads the Windows Internet Options proxy settings from the registry and
/// returns the appropriate Chromium command-line flag string to pass to
/// [`WebviewWindowBuilder::additional_browser_args`].
///
/// Decision table (evaluated top-to-bottom, first match wins):
///
/// | AutoConfigURL | ProxyEnable | ProxyServer | AutoDetect | Chromium flag              |
/// |---------------|-------------|-------------|------------|----------------------------|
/// | non-empty     | any         | any         | any        | `--proxy-pac-url=<url>`    |
/// | empty         | 1           | non-empty   | any        | `--proxy-server=<host:port>` |
/// | empty         | 0 / absent  | absent      | 1          | `--no-proxy-server`        |
/// | empty         | 0 / absent  | absent      | 0          | `--no-proxy-server`        |
///
/// `--disable-background-networking` is always appended.
///
/// ## Why `--no-proxy-server` for both AutoDetect=0 and AutoDetect=1
///
/// Even when `AutoDetect=0` (IE "Automatically detect settings" unchecked),
/// Chromium's network process still calls `WinHttpGetProxyForUrl()` with the
/// `WINHTTP_AUTOPROXY_AUTO_DETECT` flag as part of its system-proxy resolver.
/// On networks without a WPAD server this times out after **~27 seconds**
/// before falling back to DIRECT.  Because the user has no proxy configured at
/// all we can safely tell Chromium to go DIRECT immediately via
/// `--no-proxy-server`, bypassing all WinHTTP proxy discovery.
#[cfg(target_os = "windows")]
fn resolve_webview2_proxy_args() -> String {
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";

    // Single `reg query` call to read all values from the key at once.
    let reg_output = std::process::Command::new("reg")
        .args(["query", KEY])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();

    let mut auto_detect: u32 = 0;
    let mut proxy_enable: u32 = 0;
    let mut proxy_server = String::new();
    let mut auto_config_url = String::new();

    for line in reg_output.lines() {
        // Each data line is indented and looks like:
        //   "    ValueName    REG_DWORD    0x1"
        //   "    ValueName    REG_SZ    127.0.0.1:8080"
        let trimmed = line.trim();

        if let Some(rest) = trimmed.strip_prefix("AutoDetect") {
            let rest = rest.trim();
            if let Some(hex) = rest
                .strip_prefix("REG_DWORD")
                .map(|s| s.trim().trim_start_matches("0x"))
            {
                auto_detect = u32::from_str_radix(hex, 16).unwrap_or(0);
            }
        } else if let Some(rest) = trimmed.strip_prefix("ProxyEnable") {
            let rest = rest.trim();
            if let Some(hex) = rest
                .strip_prefix("REG_DWORD")
                .map(|s| s.trim().trim_start_matches("0x"))
            {
                proxy_enable = u32::from_str_radix(hex, 16).unwrap_or(0);
            }
        } else if let Some(rest) = trimmed.strip_prefix("ProxyServer") {
            let rest = rest.trim();
            if let Some(val) = rest.strip_prefix("REG_SZ") {
                proxy_server = val.trim().to_string();
            }
        } else if let Some(rest) = trimmed.strip_prefix("AutoConfigURL") {
            let rest = rest.trim();
            if let Some(val) = rest.strip_prefix("REG_SZ") {
                auto_config_url = val.trim().to_string();
            }
        }
    }

    log::info!(
        "[MessengerX][Proxy] auto_detect={auto_detect} proxy_enable={proxy_enable} \
         proxy_server={proxy_server:?} auto_config_url={auto_config_url:?}"
    );

    let proxy_flag = if !auto_config_url.is_empty() {
        // Explicit PAC URL — hand it straight to Chromium; no WPAD discovery needed.
        format!("--proxy-pac-url={auto_config_url}")
    } else if proxy_enable == 1 && !proxy_server.is_empty() {
        // Manual proxy server — bypass all auto-detection.
        format!("--proxy-server={proxy_server}")
    } else if auto_detect == 1 {
        // WPAD auto-detect is on but there is no actual proxy server configured.
        // Skip discovery to avoid the ~27 s WPAD timeout on networks without a
        // WPAD server.  Direct connection is the correct behaviour here.
        "--no-proxy-server".to_string()
    } else {
        // No proxy configured at all — but Chromium's WinHTTP proxy resolver
        // still probes for WPAD via WinHttpGetProxyForUrl() even when
        // AutoDetect=0, causing a ~27 s timeout on networks without a WPAD
        // server.  Bypass all discovery and go DIRECT immediately.
        "--no-proxy-server".to_string()
    };

    log::info!("[MessengerX][Proxy] webview2_proxy_flag={proxy_flag:?}");

    if proxy_flag.is_empty() {
        "--disable-background-networking".to_string()
    } else {
        format!("{proxy_flag} --disable-background-networking")
    }
}

/// How long a previously consumed sender hint stays available for the
/// typing-indicator-rearm fallback after the original count-rise dispatch
/// already consumed the live hint.  Long enough to span a typical typing
/// pause + reply burst, short enough to avoid attributing a later message
/// from a different conversation to the previous sender.
const SENDER_HINT_RETAIN: std::time::Duration = std::time::Duration::from_secs(10);

/// Cache of sender names extracted from the JS DOM scraper and pushed to
/// Rust via the `__MX_SENDER_V1__` document.title side-channel.
///
/// See the field-level docs at the [`SenderHintCache::default`]-constructed
/// instance in `setup_app` for the lifecycle.
#[derive(Default, Debug)]
struct SenderHintCache {
    /// Fresh hint pending consumption by the next count-rise notification.
    /// Cleared (`take`) by the worker as soon as it matches `count`.
    live: Option<(u32, String, std::time::Instant)>,
    /// Last sender that was successfully consumed from `live`, kept for
    /// [`SENDER_HINT_RETAIN`] so the typing-indicator-rearm path can
    /// re-attribute the rearm fire to the same author when no fresh
    /// `live` hint is available.  `Instant` is the time of consumption,
    /// not the time the hint was originally produced.
    retained: Option<(String, std::time::Instant)>,
}

/// Format a single log line in the app's standard desktop format using a
/// caller-supplied timestamp.
///
/// This mirrors `tauri-plugin-log`'s default desktop format
/// (`[date][time][target][LEVEL] message`) but is driven by the timestamp we
/// pass in, so we can use **local** time instead of UTC. The plugin's built-in
/// `TimezoneStrategy::UseLocal` calls `OffsetDateTime::now_local()` on the
/// emitting thread; in a multi-threaded process the `time` crate refuses to
/// determine the local offset and silently falls back to UTC — which is why
/// our logs were ~1 hour off. `chrono::Local` (backed by `iana-time-zone`) is
/// thread-safe and resolves the local zone correctly, so the real formatter
/// passes `chrono::Local::now()` here.
///
/// Kept generic and pure so it can be unit-tested with a fixed timestamp.
fn format_log_line<Tz>(
    now: &chrono::DateTime<Tz>,
    target: &str,
    level: log::Level,
    message: &dyn std::fmt::Display,
) -> String
where
    Tz: chrono::TimeZone,
    Tz::Offset: std::fmt::Display,
{
    format!(
        "[{}][{}][{}][{}] {}",
        now.format("%Y-%m-%d"),
        now.format("%H:%M:%S"),
        target,
        level,
        message
    )
}

/// Number of days of rotated log archives to retain on disk.
const LOG_RETENTION_DAYS: u64 = 7;

/// Decide whether an executable path indicates the app is running under macOS
/// **App Translocation** (Gatekeeper path randomization).
///
/// When an ad-hoc-signed / un-notarized `.app` carries the `com.apple.quarantine`
/// xattr (set automatically when a CI artifact is downloaded via a browser),
/// Gatekeeper executes it from an ephemeral read-only mount such as
/// `/private/var/folders/<…>/AppTranslocation/<UUID>/d/Messenger X.app`. In that
/// mode the persistent log file is not created in `~/Library/Logs/<id>/` and
/// native notifications do not deliver reliably — making the build appear
/// completely broken even though the process is running. Detecting the
/// `/AppTranslocation/` segment lets us warn the tester to dequarantine
/// (`xattr -dr com.apple.quarantine "/Applications/Messenger X.app"`).
///
/// Pure helper so the path policy can be unit-tested without a real bundle.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_translocated_path(exe_path: &str) -> bool {
    exe_path.contains("/AppTranslocation/")
}

/// Decide whether a file in the log directory is a prunable rotated archive.
///
/// `tauri-plugin-log`'s `KeepAll` rotation renames the active file to
/// `{prefix}_{date}.log` (and a defensive `…log.bak`) when it exceeds the max
/// size. The active file (`{prefix}.log`) has no `_` after the prefix, so we
/// only ever target `{prefix}_…` archives and never the live log. Files are
/// pruned once their age exceeds the retention window.
///
/// Pure helper so the age/name policy can be unit-tested without touching the
/// filesystem.
fn is_prunable_archived_log(
    file_name: &str,
    prefix: &str,
    age_secs: u64,
    max_age_secs: u64,
) -> bool {
    // Check `{prefix}_` without allocating: strip the prefix, then verify the
    // next character is `_` (the separator used by tauri-plugin-log KeepAll).
    file_name
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('_'))
        && age_secs > max_age_secs
}

/// Delete rotated log archives older than [`LOG_RETENTION_DAYS`].
///
/// Runs once at startup. Only `{prefix}_*` archives are considered; the active
/// `{prefix}.log` is always preserved.  Errors are never fatal — log pruning
/// must not block app startup — and are logged at two levels:
///
/// * **`debug`** — expected / low-severity: directory not yet created (first
///   launch), unreadable `read_dir` entry, unreadable metadata/mtime (file
///   is kept with age=0 so nothing is accidentally deleted).
/// * **`warn`** — unexpected: `remove_file` failed for an archive that
///   *should* have been deleted (file still exists after the age check).
fn prune_old_logs(log_dir: &std::path::Path, prefix: &str, max_age_days: u64) {
    let max_age_secs = max_age_days.saturating_mul(24 * 60 * 60);
    let entries = match std::fs::read_dir(log_dir) {
        Ok(entries) => entries,
        Err(e) => {
            log::debug!(
                "[MessengerX][Log] Skipping log prune; cannot read {}: {e}",
                log_dir.display()
            );
            return;
        }
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0u32;
    for entry_result in entries {
        let entry = match entry_result {
            Ok(e) => e,
            Err(e) => {
                log::debug!("[MessengerX][Log] Skipping unreadable log dir entry: {e}");
                continue;
            }
        };
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let age_secs = match entry.metadata().and_then(|m| m.modified()) {
            Ok(mtime) => now.duration_since(mtime).map(|d| d.as_secs()).unwrap_or(0),
            Err(e) => {
                log::debug!(
                    "[MessengerX][Log] Cannot read metadata for {file_name}, skipping: {e}"
                );
                0
            }
        };
        if is_prunable_archived_log(&file_name, prefix, age_secs, max_age_secs) {
            if let Err(e) = std::fs::remove_file(entry.path()) {
                log::warn!("[MessengerX][Log] Failed to prune old log {file_name}: {e}");
            } else {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        log::info!(
            "[MessengerX][Log] Pruned {removed} log archive(s) older than {max_age_days} days"
        );
    }
}

/// Opens the Messenger X log file on Linux.
///
/// Every Linux desktop ships with a text editor registered for `text/plain`,
/// so `xdg-open` on a `.txt` file is the primary — and usually sufficient —
/// approach.  `.log` files often have no MIME handler registered, so a
/// `/tmp/messengerx-log.txt` symlink is used instead of the real path.
///
/// All spawns strip `LD_LIBRARY_PATH`/`LD_PRELOAD` — the AppImage runtime
/// injects these with stale paths, causing child processes to fail silently
/// (same root cause as the `notify-send` fix in v1.4.1).
///
/// Strategy — first success wins:
///   1. **`xdg-open` on `/tmp/messengerx-log.txt` symlink** — opens in the
///      user's default text editor (gedit, kate, mousepad, xed, VS Code, …)
///      regardless of which DE or editor they have installed.
///   2. **Terminal + `less`** — fallback if `xdg-open` is absent or fails.
///      `x-terminal-emulator` (Debian/Ubuntu/Mint update-alternatives standard)
///      then `xterm` (X11 base, near-universal), then others.
///   3. **`xdg-open` on the log directory** — file-manager last resort.
#[cfg(target_os = "linux")]
fn open_log_on_linux(log_dir: &std::path::Path, log_file: &std::path::Path) {
    let file_exists = log_file.exists();
    let mut opened = false;

    if file_exists {
        // -------------------------------------------------------------------
        // 1.  xdg-open via .txt symlink — opens in the default text editor.
        //
        // Every Linux desktop distro registers a text editor for text/plain.
        // .log files often have no handler, so we symlink to .txt so that
        // xdg-open picks the correct MIME type and launches the editor the
        // user already has (gedit, kate, mousepad, xed, VS Code, etc.).
        // AppImage env vars are stripped so xdg-open loads system libraries.
        // -------------------------------------------------------------------
        let tmp_link = std::env::temp_dir().join("messengerx-log.txt");
        let _ = std::fs::remove_file(&tmp_link);
        let target = if std::os::unix::fs::symlink(log_file, &tmp_link).is_ok() {
            log::info!("[MessengerX] view_logs: created .txt symlink");
            tmp_link.as_path()
        } else {
            log::warn!("[MessengerX] view_logs: symlink failed, using .log directly");
            log_file
        };
        match std::process::Command::new("xdg-open")
            .arg(target)
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("LD_PRELOAD")
            .spawn()
        {
            Ok(_) => {
                log::info!("[MessengerX] view_logs: xdg-open on {}", target.display());
                opened = true;
            }
            Err(e) => {
                log::warn!("[MessengerX] view_logs: xdg-open failed: {e}");
                let _ = std::fs::remove_file(&tmp_link);
            }
        }

        // -------------------------------------------------------------------
        // 2.  Terminal + less — fallback when xdg-open is absent or fails.
        //
        // x-terminal-emulator is the Debian/Ubuntu/Mint update-alternatives
        // entry pointing to the user's configured default terminal.
        // xterm is in the X11 base and is available on virtually every Linux
        // desktop installation.  The log file path is passed as a direct arg
        // (Command::arg handles spaces; no sh -c quoting needed).
        // -------------------------------------------------------------------
        if !opened {
            let terminals: &[(&str, &[&str])] = &[
                ("x-terminal-emulator", &["-e", "less"]),
                ("xterm", &["-e", "less"]),
                ("gnome-terminal", &["--", "less"]),
                ("xfce4-terminal", &["-e", "less"]),
                ("konsole", &["-e", "less"]),
                ("mate-terminal", &["-e", "less"]),
                ("lxterminal", &["-e", "less"]),
                ("tilix", &["-e", "less"]),
            ];
            for (term, pre) in terminals {
                match std::process::Command::new(term)
                    .args(*pre)
                    .arg(log_file)
                    .env_remove("LD_LIBRARY_PATH")
                    .env_remove("LD_PRELOAD")
                    .spawn()
                {
                    Ok(_) => {
                        log::info!("[MessengerX] view_logs: opened in terminal {term}");
                        opened = true;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => log::warn!("[MessengerX] view_logs: {term} error: {e}"),
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // 3.  Open the log directory — file manager, absolute last resort.
    // -----------------------------------------------------------------------
    if !opened {
        let _ = std::fs::create_dir_all(log_dir);
        match std::process::Command::new("xdg-open")
            .arg(log_dir)
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("LD_PRELOAD")
            .spawn()
        {
            Ok(_) => log::info!("[MessengerX] view_logs: opened log directory in file manager"),
            Err(e) => log::warn!("[MessengerX] view_logs: xdg-open dir failed: {e}"),
        }
    }
}

/// Run the Tauri application.
///
/// Registers all plugins, builds the main webview window with JS injection
/// scripts and navigation policy, sets up a system-tray icon, and starts the
/// periodic snapshot timer.
pub fn run() {
    #[cfg(target_os = "linux")]
    configure_linux_runtime_env();

    tauri::Builder::default()
        .plugin(
            tauri_plugin_log::Builder::new()
                .targets([
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
                        file_name: Some("messengerx".to_string()),
                    }),
                ])
                // Use local time, not UTC. The plugin's built-in `UseLocal`
                // strategy relies on the `time` crate, which refuses to read the
                // local offset from a multi-threaded process and silently falls
                // back to UTC (logs were ~1 h off). `chrono::Local` is
                // thread-safe and resolves the zone correctly.
                .format(|out, message, record| {
                    out.finish(format_args!(
                        "{}",
                        format_log_line(
                            &chrono::Local::now(),
                            record.target(),
                            record.level(),
                            message,
                        )
                    ))
                })
                // Retain rotated archives (date-stamped) rather than discarding
                // them on every rotation. `KeepOne` deleted same-day logs as soon
                // as the file hit `max_file_size`; `KeepAll` + a startup
                // age-based prune (see `prune_old_logs`) keeps the last
                // `LOG_RETENTION_DAYS` days instead.
                .max_file_size(5_000_000)
                .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepAll)
                .build(),
        )
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_window_state::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .manage(commands::ApprovedSavePaths::default())
        .setup(|app| {
            setup_app(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::send_notification,
            commands::update_unread_count,
            commands::get_settings,
            commands::save_settings,
            commands::save_snapshot,
            commands::load_snapshot,
            commands::clear_all_data,
            commands::open_external,
            commands::fetch_link_preview,
            commands::get_link_previews_enabled,
            commands::set_zoom,
            commands::get_zoom,
            commands::check_for_update,
            commands::install_update,
            commands::set_autostart,
            commands::is_autostart_enabled,
            commands::js_log,
            commands::get_window_focused,
            commands::clear_last_messenger_url,
            commands::pick_save_path,
            commands::write_file_bytes,
            commands::save_dom_snapshot,
            commands::open_devtools,
            commands::open_popup,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            // Phase A diagnostic: log RunEvent::Ready timing for first-paint
            // correlation (H3 Win11 white screen).
            if let tauri::RunEvent::Ready = event {
                log::info!("[MessengerX][Boot] RunEvent::Ready fired");
            }

            // Windows 11 (especially on some ARM devices) can ignore a focus
            // request if it happens too early during setup. Apply the
            // startup foreground workaround after the runtime reports Ready,
            // but only for a window that setup has already decided should be
            // visible.
            // Use if cfg!() instead of #[cfg()] so that app_handle is
            // referenced on all platforms, avoiding an unused-variable warning
            // on Linux where no cfg-gated block references it.
            if cfg!(target_os = "windows") {
                if let tauri::RunEvent::Ready = event {
                    if let Some(window) = app_handle.get_webview_window("main") {
                        if matches!(window.is_visible(), Ok(true)) {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                        }
                    }
                }
            }

            // macOS: clicking the Dock icon while all windows are hidden should
            // bring the main window back (applicationShouldHandleReopen).
            // Must stay #[cfg()] — RunEvent::Reopen is a macOS-only enum
            // variant that does not exist on other platforms.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen {
                has_visible_windows,
                ..
            } = event
            {
                if !has_visible_windows {
                    if let Some(window) = app_handle.get_webview_window("main") {
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                }
            }
        });
}

// ---------------------------------------------------------------------------
// Setup helper (split out so the closure stays readable)
// ---------------------------------------------------------------------------

/// Performs one-time application setup inside the Tauri `setup` hook.
fn setup_app(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    // Phase A diagnostic: mark setup_app entry so we can correlate first-paint
    // delay with Rust-side cost (H3 Win11 white screen).
    let setup_started = std::time::Instant::now();
    log::info!("[MessengerX][Boot] setup_app start");
    // Phase A diagnostic: log_platform_environment must run AFTER the log plugin
    // is initialized (inside setup_app), not from run() where the logger is not yet
    // active. This was the bug that caused all [Env] lines to be silently dropped.
    log_platform_environment();

    // macOS App Translocation guard.  A downloaded, ad-hoc-signed / un-notarized
    // build carries `com.apple.quarantine`, so Gatekeeper runs it from an
    // ephemeral `/AppTranslocation/<UUID>/…` mount where the log file is never
    // written and native notifications do not deliver — the app appears broken
    // for no visible reason.  Detect it, log a prominent warning, and show a
    // one-time dialog telling the tester how to fix it.  No-op on Linux/Windows
    // (those platforms have no translocation) and for properly installed builds.
    #[cfg(target_os = "macos")]
    {
        let exe_path = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        if is_translocated_path(&exe_path) {
            log::warn!(
                "[MessengerX][Translocation] running translocated from {exe_path:?} — \
                 logs and notifications WILL NOT work. Remove the quarantine attribute: \
                 xattr -dr com.apple.quarantine \"/Applications/Messenger X.app\""
            );
            use tauri_plugin_dialog::DialogExt;
            app.handle()
                .dialog()
                .message(
                    "Aplikace běží v režimu macOS App Translocation (kvůli karanténě \
                     u staženého buildu), takže notifikace ani logy nefungují.\n\n\
                     Oprava: ukonči aplikaci a spusť v Terminálu:\n\
                     xattr -dr com.apple.quarantine \"/Applications/Messenger X.app\"\n\n\
                     Poté aplikaci spusť znovu.",
                )
                .title("Messenger X — akce potřebná")
                .show(|_| {});
        }
    }

    // Prune rotated log archives older than the retention window. Runs once at
    // startup; failures are logged and ignored so this never blocks boot.
    if let Ok(log_dir) = app.path().app_log_dir() {
        prune_old_logs(&log_dir, "messengerx", LOG_RETENTION_DAYS);
    }

    // Remove legacy full-page DOM snapshots left in the app-data root by
    // older builds. They can contain private conversations and are not
    // covered by the `snapshots/` cache cleanup.
    if let Err(e) = services::cache::clear_dom_snapshots(app.handle()) {
        log::warn!("[MessengerX] Failed to clear legacy DOM snapshots: {e}");
    }

    if let Err(e) = services::notification::initialize() {
        log::warn!("[MessengerX] Failed to initialize native notifications: {e}");
    }

    // ------------------------------------------------------------------
    // 1. Load persisted settings so we can bake the zoom level into the
    //    initialization script before the window is created.
    // ------------------------------------------------------------------
    // Phase M trace: measure load_settings cost (sync std::fs, can be slow on
    // first launch on Win11 if appdata dir needs to be created on a slow disk).
    let load_settings_start = std::time::Instant::now();
    let settings = services::auth::load_settings(app.handle()).unwrap_or_default();
    log::info!(
        "[MessengerX][Boot][Trace] load_settings elapsed={}ms last_url_present={} \
         start_minimized={} appearance={:?} zoom={}",
        load_settings_start.elapsed().as_millis(),
        settings.last_messenger_url.is_some(),
        settings.start_minimized,
        settings.appearance,
        settings.zoom_level,
    );
    let zoom_level = settings.zoom_level;

    // ------------------------------------------------------------------
    // 1b. Detect system locale and load translations.
    // ------------------------------------------------------------------
    let locale = services::locale::detect_locale();
    let tr = services::locale::get_translations(&locale);

    // Build a zoom-control init script that defines __messenger_setZoom
    // as a no-op stub for backward compatibility (the actual zoom is now
    // handled via the native webview.set_zoom() API, see below).
    // NOTE: We no longer use CSS body.style.zoom because it causes layout
    // issues — the page content doesn't fill the viewport at zoom < 100%.
    let zoom_init_script =
        "(function() { window.__messenger_setZoom = function() {}; })();".to_string();

    // Build the offline banner script with the translated banner text.
    let offline_banner_script = build_offline_banner_script(&tr.offline_banner);

    // Clone translated strings needed inside the offline fallback thread.
    let offline_banner_text = tr.offline_banner.clone();
    let loading_offline_text = tr.loading_offline.clone();

    // ------------------------------------------------------------------
    // 2. Clone the app handle for the navigation callback closure.
    //    The closure is `Send + Sync + 'static`, so it needs an owned
    //    handle that can outlive the setup function.
    // ------------------------------------------------------------------
    let nav_app_handle = app.handle().clone();

    // ------------------------------------------------------------------
    // Phase K: crash detection state.
    //
    // If `title` becomes "" after a successful load, this almost certainly
    // means the WebKitWebProcess has crashed.  On Linux/VMware this is
    // triggered by `GStreamer element autoaudiosink not found` → NULL
    // pointer dereference inside WebKit's media pipeline.
    //
    // `had_good_title` is set to `true` the first time we see a title that
    // looks like a real Messenger page ("Messenger", "(N) Messenger", …).
    // When we then observe `title=""` we log a WARN and schedule an auto-
    // reload (up to MAX_CRASH_RELOADS times per session).
    // ------------------------------------------------------------------
    let had_good_title = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let crash_reload_count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    // Timestamp for the current uninterrupted stable page generation. Reset on
    // navigation/crash so an older page cannot clear newer crash attempts.
    let crash_stable_since = std::sync::Arc::new(std::sync::Mutex::new(None::<std::time::Instant>));
    // Serializes persisted-thread writes. A crash advances the generation
    // before clearing, invalidating save workers queued for the crashed page.
    let last_url_writes = std::sync::Arc::new(LastUrlWriteCoordinator::default());
    // Set to `true` by `on_navigation` the first time a navigation to a
    // `www.messenger.com` URL is allowed through the policy callback.
    // (`on_navigation` is a policy hook that may also return `false` to
    // cancel; it is NOT a navigation-committed signal.)
    // `had_good_title` must NOT be set from the `loading.html` splash page
    // title ("Messenger X") — that would cause a false-positive CrashDetect
    // when the page title briefly clears during the initial SPA navigation on
    // macOS WKWebView.
    let messenger_com_navigated = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The document title briefly becomes `""` during certain events:
    //   • macOS WKWebView: on EVERY SPA navigation (not only after a real
    //     WebKit crash) — thread-to-thread navigation clears the title.
    //   • Linux WebKitGTK: on `window.location.reload()` (e.g. appearance
    //     toggle) AND on real WebKitWebProcess crashes.
    // To avoid false-positive CrashDetect fires on both platforms we track
    // whether the page has finished loading via `page_load_stable`:
    //   • Reset to `false` in `on_navigation` for www.messenger.com
    //     (navigation has started, page is not yet stable).
    //   • Set to `true` in `on_page_load::Finished` for www.messenger.com
    //     (DOMContentLoaded-equivalent; page is now stable).
    // `had_good_title` may only be set when `page_load_stable` is `true`,
    // and CrashDetect may only fire when it is `true` (all platforms).
    // Real crashes that happen AFTER the page has fully loaded still fire
    // correctly because `page_load_stable` is `true` at that point.
    let page_load_stable = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // ------------------------------------------------------------------
    // Sender-hint cache.
    //
    // `live`     – Fresh hint emitted by the JS side-channel
    //              (`__MX_SENDER_V1__?count=…&sender=…` document.title sentinel).
    //              Stored by the title-change handler, consumed by the
    //              `count > 0` worker when a notification is being dispatched.
    //              Taken via `Option::take` so the same hint cannot satisfy
    //              two unrelated count-rises.
    // `retained` – Last successfully consumed sender, kept for
    //              `SENDER_HINT_RETAIN` (~10 s) so the typing-indicator-rearm
    //              path (count drops to 0 from typing, then returns) can
    //              re-use the same author when no fresh `live` hint has been
    //              re-emitted by JS for the same conversation.  Without this
    //              the rearm fire falls back to the generic "Nová zpráva"
    //              title even when the originating sender is still known.
    // ------------------------------------------------------------------
    let pending_sender_hint =
        std::sync::Arc::new(std::sync::Mutex::new(SenderHintCache::default()));
    // Set to `true` after a confirmed WebKitWebProcess crash (title became ""
    // after a good load).  When active on Linux, the `on_navigation` handler
    // blocks the fbsbx.com maw_proxy_page that is known to trigger the
    // GStreamer NULL-pointer deref, giving the reloaded page a chance to
    // finish loading without immediately crashing again.
    let post_crash_proxy_block = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    // ------------------------------------------------------------------
    // 3. Determine initial URL based on connectivity.
    //    If offline, load a local fallback page instead of messenger.com.
    // ------------------------------------------------------------------
    // Phase M trace: is_likely_online does a TcpStream::connect_timeout(2s)
    // — if DNS or routing is degraded this can dominate boot time on Win11.
    let online_check_start = std::time::Instant::now();
    let is_online = services::network::is_likely_online();
    log::info!(
        "[MessengerX][Boot][Trace] is_likely_online elapsed={}ms result={is_online}",
        online_check_start.elapsed().as_millis()
    );
    // Phase M trace: surface the URL-resolution decision so the persisted-URL
    // safe-check verdict (Commit-A diagnostic ground truth) is visible without
    // re-running the binary in dev.  Empty `last_url_raw` means first-launch.
    let last_url_raw = settings.last_messenger_url.as_deref().unwrap_or("");
    let last_url_safe = !last_url_raw.is_empty() && is_safe_messenger_startup_url(last_url_raw);
    #[allow(unused_mut)]
    let mut startup_url = settings
        .last_messenger_url
        .as_deref()
        .filter(|u| is_safe_messenger_startup_url(u))
        .unwrap_or("https://www.messenger.com/");

    // Linux: if GStreamer codecs are missing, avoid thread URLs on startup
    // because media-heavy pages (videos, GIFs) trigger WebKitWebProcess
    // crashes via GStreamer NULL-pointer derefs.
    #[cfg(target_os = "linux")]
    {
        if !has_gstreamer_codecs() && startup_url.contains("/t/") {
            log::warn!(
                "[MessengerX][Boot][Linux] GStreamer codecs missing and startup URL \
                 is a thread ({startup_url}) — falling back to messenger.com root \
                 to avoid WebKit crash on media load. Install: \
                 sudo apt install gstreamer1.0-plugins-bad gstreamer1.0-libav"
            );
            startup_url = "https://www.messenger.com/";
        }
    }

    log::info!(
        "[MessengerX][Boot][Trace] startup_url decision: last_raw={last_url_raw:?} \
         safe={last_url_safe} chosen={startup_url:?}"
    );
    // When online, start with the local loading.html so the window shows a
    // spinner immediately (instead of a blank white screen) while WebView2
    // initialises its network stack.  After build() we navigate to the real
    // messenger.com URL in a background thread.  WebView2 keeps the previous
    // page visible until ContentLoading fires for the new navigation, so the
    // spinner stays on-screen for the entire ~27 s network-init gap.
    // When offline, go straight to index.html (the offline fallback) as before.
    let (webview_url, navigate_after_build) = if is_online {
        log::info!("[MessengerX][Boot] initial_url={startup_url} (via loading.html splash)");
        let target_url = url::Url::parse(startup_url)?;
        (WebviewUrl::App("loading.html".into()), Some(target_url))
    } else {
        log::info!("[MessengerX] Offline at startup — loading local fallback page");
        (WebviewUrl::App("index.html".into()), None)
    };

    // Build the scrollbar-fix script with platform-specific behaviour.
    // On macOS the native overlay scrollbar is hidden (scrollbar-width:none)
    // because the transparent scrollbar track was revealing the chat-theme
    // gradient behind it. On other platforms we use custom webkit-scrollbar.
    let scrollbar_fix_script = build_scrollbar_fix_script(cfg!(target_os = "macos"));

    // Build the appearance override script (overrides window.matchMedia so
    // that prefers-color-scheme queries return the forced mode).
    let appearance_script = build_appearance_script(&settings.appearance);
    let link_preview_script = build_link_preview_script(settings.link_previews_enabled);

    // ------------------------------------------------------------------
    // 4. Build the main window programmatically.
    // ------------------------------------------------------------------
    // Phase M trace: WebviewWindowBuilder construction starts here.  The
    // `.build()?` call below is the synchronous handoff to the OS WebView
    // (WebView2 on Windows, WebKitGTK on Linux, WKWebView on macOS) — on
    // Win11 first-run this can include WebView2 runtime initialization,
    // which historically dominates the 27 s white-screen gap.
    let webview_build_started = std::time::Instant::now();
    let builder = WebviewWindowBuilder::new(app, "main", webview_url)
        .title("Messenger X")
        .inner_size(1200.0, 800.0)
        .min_inner_size(400.0, 300.0)
        .resizable(true)
        .visible(!settings.start_minimized)
        // Disable Tauri's internal drag-drop handler on macOS so that the
        // WKWebView receives native HTML5 drag-and-drop events instead.
        // Without this, Tao's NSDraggingDestination intercepts all drops
        // and they never reach Messenger's JS handlers.
        .disable_drag_drop_handler()
        // Inject all JS at document-start.
        .initialization_script(NOTIFICATION_OVERRIDE_SCRIPT)
        .initialization_script(UNREAD_OBSERVER_SCRIPT)
        .initialization_script(DIAGNOSTIC_TELEMETRY_SCRIPT)
        .initialization_script(AUDIO_HOOK_SCRIPT)
        .initialization_script(MEDIA_ERROR_LOGGER_SCRIPT)
        .initialization_script(MEDIA_LOAD_LOGGER_SCRIPT)
        .initialization_script(DRAG_DROP_LOGGER_SCRIPT)
        .initialization_script(GIF_DEBUG_SCRIPT)
        .initialization_script(CONSOLE_ERROR_LOGGER_SCRIPT)
        .initialization_script(NETWORK_LOGGER_SCRIPT)
        .initialization_script(WEBSOCKET_LOGGER_SCRIPT)
        .initialization_script(PERFORMANCE_LOGGER_SCRIPT)
        .initialization_script(OFFLINE_DIALOG_HIDER_SCRIPT)
        .initialization_script(&offline_banner_script)
        .initialization_script(&zoom_init_script)
        .initialization_script(&scrollbar_fix_script)
        .initialization_script(&appearance_script)
        .initialization_script(CALL_COMPAT_SCRIPT)
        .initialization_script(CALL_BUTTON_UNLOCK_SCRIPT)
        .initialization_script(WINDOW_OPEN_OVERRIDE_SCRIPT)
        .initialization_script(&link_preview_script);

    // On Linux, inject the Visibility API shim so that Rust can push the real
    // focus state and Messenger correctly fires desktop notifications when the
    // window is not active.  On each page load the shim immediately resyncs
    // _hidden from the actual OS window-focus state via IPC (get_window_focused)
    // so that re-navigations (e.g. logout) never inherit a stale startup value.
    #[cfg(target_os = "linux")]
    let builder = builder.initialization_script(VISIBILITY_OVERRIDE_SCRIPT);

    // On Linux, suppress the GNOME MPRIS media-player widget that would
    // otherwise display Messenger conversation titles / contact names in the
    // notification shade.  See MEDIA_SESSION_SUPPRESS_SCRIPT doc comment.
    #[cfg(target_os = "linux")]
    let builder = builder.initialization_script(MEDIA_SESSION_SUPPRESS_SCRIPT);

    // On Windows, pass Chromium flags directly via the WebviewWindowBuilder
    // `additional_browser_args` API.  This is the *only* reliable way to reach
    // WebView2's AdditionalBrowserArguments setting — the env-var approach
    // (WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS) is silently overridden by WRY
    // when it calls CreateCoreWebView2EnvironmentWithOptions.
    //
    // `resolve_webview2_proxy_args()` reads the Windows Internet Options proxy
    // settings from the registry and picks the correct Chromium proxy flag:
    //   - PAC URL configured → --proxy-pac-url=<url>
    //   - Manual proxy      → --proxy-server=<host:port>
    //   - WPAD only (no actual proxy server) → --no-proxy-server
    //                         (avoids the ~27 s WPAD discovery timeout)
    //   - No proxy at all   → (no proxy flag)
    // Always appends --disable-background-networking.
    #[cfg(target_os = "windows")]
    let proxy_args = resolve_webview2_proxy_args();
    #[cfg(target_os = "windows")]
    let builder = builder.additional_browser_args(&proxy_args);

    // Pre-clone the app handle for the download-completion notification.
    // `nav_app_handle` is moved into the `on_navigation` closure below.
    let dl_app_handle = nav_app_handle.clone();
    // Pre-clone for the `on_new_window` popup handler.
    let popup_app_handle = nav_app_handle.clone();

    let webview = builder
        // Spoof a desktop Chrome UA so Messenger serves its full web-app.
        .user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
         AppleWebKit/537.36 (KHTML, like Gecko) \
         Chrome/136.0.0.0 Safari/537.36",
        )
        // ------------------------------------------------------------------
        // Phase G: Rust-side title-change unread-count detection.
        //
        // On Windows (WebView2) and Linux (WebKitGTK), Tauri v2 blocks
        // invoke() from remote origins (https://www.messenger.com) at the
        // WebView layer regardless of the capabilities `"remote"` block —
        // that block is designed for iOS/Android, not desktop WebViews.
        //
        // This handler fires whenever document.title changes (via Wry's
        // cross-platform title-changed hook) — no IPC, no origin checks.
        // Messenger sets the title to "(N) Messenger" for N unread messages
        // and back to "Messenger" when all are read.  Parsing that title
        // gives us the unread count without JS→Rust IPC at all.
        //
        // On macOS (where invoke() already works) this also fires but
        // NOTIF_STATE deduplication suppresses double-notifications when
        // the same count is reported by both paths.
        // ------------------------------------------------------------------
        .on_document_title_changed({
            let had_good_title = had_good_title.clone();
            let crash_reload_count = crash_reload_count.clone();
            let crash_stable_since = crash_stable_since.clone();
            let last_url_writes = last_url_writes.clone();
            let pending_sender_hint = pending_sender_hint.clone();
            let post_crash_proxy_block = post_crash_proxy_block.clone();
            let messenger_com_navigated = messenger_com_navigated.clone();
            let page_load_stable = page_load_stable.clone();
            let crash_app_handle = nav_app_handle.clone();
            move |webview_window, title| {
                const SENDER_HINT_PREFIX: &str = "__MX_SENDER_V1__?";
                if let Some(query) = title.strip_prefix(SENDER_HINT_PREFIX) {
                    let mut count_hint = None;
                    let mut sender_hint = None;
                    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
                        match key.as_ref() {
                            "count" => count_hint = value.parse::<u32>().ok(),
                            "sender" => {
                                let s = value.trim();
                                if !s.is_empty() && s.len() <= 120 {
                                    sender_hint = Some(s.to_string());
                                }
                            }
                            _ => {}
                        }
                    }

                    if let (Some(count), Some(sender)) = (count_hint, sender_hint) {
                        match pending_sender_hint.lock() {
                            Ok(mut hint) => {
                                hint.live =
                                    Some((count, sender.clone(), std::time::Instant::now()));
                                log::info!(
                                    "[MessengerX][SenderHint] stored count={} sender={:?}",
                                    count,
                                    sender,
                                );
                            }
                            Err(e) => log::warn!(
                                "[MessengerX][SenderHint] mutex poisoned; dropping hint: {e}"
                            ),
                        }
                    } else {
                        log::warn!(
                            "[MessengerX][SenderHint] malformed title payload: {:?}",
                            title
                        );
                    }

                    return;
                }

                // Parse "(N)" prefix — same logic as JS getUnreadCountFromTitle().
                let count: u32 = title
                    .trim_start()
                    .strip_prefix('(')
                    .and_then(|s| s.split_once(')'))
                    .and_then(|(n, _)| n.parse::<u32>().ok())
                    .unwrap_or(0);

                // Do NOT extract sender from "(N) SENDER | Messenger" — SENDER is the
                // *currently open* conversation, not the author of the new message.
                // Example: user has "Karel Novák" open; "Jouda" sends a message →
                // title becomes "(1) Karel Novák | Messenger" → wrong sender.
                // A DOM-derived sender hint may arrive shortly after the title
                // count via the `__MX_SENDER_V1__` sentinel side channel above.
                // We intentionally do NOT parse the title's `SENDER | Messenger`
                // segment here (Phase J: that segment is the open conversation,
                // not necessarily the message author).  The spawned update below
                // waits briefly for a verified DOM hint before firing.

                // Detect typing indicator: count==0 AND title is not the plain
                // "Messenger" (all-read) AND has no "(N)" prefix AND the title is
                // not empty AND does not contain " | Messenger" (which indicates a
                // background conversation tab title like "Alice | Messenger" —
                // Bug 2 false positive) AND the title is not blank (Bug 3: empty
                // title from WebKitWebProcess crash must not be classified as typing).
                let is_typing_indicator = count == 0
                    && !title.trim().is_empty()
                    && title.trim() != "Messenger"
                    && !title.trim_start().starts_with('(')
                    && !title.contains(" | Messenger");

                log::info!(
                    "[MessengerX][TitleChange] title={:?} parsed_count={} is_typing={} sender_hint_wait={}",
                    title,
                    count,
                    is_typing_indicator,
                    count > 0,
                );
                let app = webview_window.app_handle().clone();
                let sender_hint = pending_sender_hint.clone();
                std::thread::spawn(move || {
                    let sender = if count > 0 {
                        let deadline = std::time::Instant::now()
                            + std::time::Duration::from_millis(1_200);
                        let resolved = loop {
                            let mut peek_retained: Option<String> = None;
                            match sender_hint.lock() {
                                Ok(mut hint) => {
                                    if let Some((hint_count, sender, stored_at)) = hint.live.take()
                                    {
                                        let age = stored_at.elapsed();
                                        // Use hint if it's very fresh (< 500ms) regardless of count,
                                        // OR if count matches and hint is < 3s old.
                                        // DOM count may differ from title count (e.g. DOM sees 3
                                        // unread threads but title only shows (1)), but the sender
                                        // name is still valid.
                                        if age <= std::time::Duration::from_millis(500)
                                            || (hint_count == count
                                                && age <= std::time::Duration::from_secs(3))
                                        {
                                            log::info!(
                                                "[MessengerX][SenderHint] using DOM sender hint count={} sender={:?} age={}ms (hint_count={})",
                                                count,
                                                sender,
                                                age.as_millis(),
                                                hint_count,
                                            );
                                            // Promote to retained so a typing-
                                            // indicator-rearm fire (same conv,
                                            // count drops to 0 then returns)
                                            // can re-attribute the fire to the
                                            // same author without waiting for
                                            // a fresh JS hint that may never
                                            // arrive (DOM unchanged).
                                            hint.retained =
                                                Some((sender.clone(), std::time::Instant::now()));
                                            break sender;
                                        }

                                        log::info!(
                                            "[MessengerX][SenderHint] dropping stale hint count={} for parsed_count={} age={}ms",
                                            hint_count,
                                            count,
                                            age.as_millis(),
                                        );
                                    }

                                    // No live hint — peek retained for fallback
                                    // (do not consume yet; only used if the wait
                                    // deadline elapses with no live hint).
                                    if let Some((sender, consumed_at)) = &hint.retained {
                                        if consumed_at.elapsed() <= SENDER_HINT_RETAIN {
                                            peek_retained = Some(sender.clone());
                                        }
                                    }
                                }
                                Err(e) => {
                                    log::warn!(
                                        "[MessengerX][SenderHint] mutex poisoned; using generic sender: {e}"
                                    );
                                    break String::new();
                                }
                            }

                            if std::time::Instant::now() >= deadline {
                                if let Some(sender) = peek_retained {
                                    log::info!(
                                        "[MessengerX][SenderHint] using retained sender (typing-rearm fallback) sender={:?} count={}",
                                        sender,
                                        count,
                                    );
                                    break sender;
                                }
                                log::info!(
                                    "[MessengerX][SenderHint] deadline reached with no hint for count={}",
                                    count,
                                );
                                break String::new();
                            }
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        };
                        resolved
                    } else {
                        String::new()
                    };

                    if let Err(e) = crate::commands::update_unread_count_from_title(
                        count,
                        sender,
                        is_typing_indicator,
                        app,
                    ) {
                        log::warn!("[MessengerX][TitleChange] update_unread_count error: {e}");
                    }
                });

                // ---------------------------------------------------------
                // Phase K: WebKitWebProcess crash detection + auto-reload.
                //
                // A "good" title contains "Messenger", meaning the SPA has
                // loaded successfully at least once this session.  If the
                // title subsequently becomes empty ("") the WebKitWebProcess
                // has almost certainly crashed (on Linux/VMware this is
                // caused by a NULL-pointer deref inside GStreamer's audio
                // pipeline when autoaudiosink is not found).
                //
                // Guard: had_good_title is reset before each reload so that
                // a series of back-to-back crashes doesn't bypass the count.
                //
                // ---------------------------------------------------------
                // CrashDetect: `had_good_title` arming and fire condition.
                //
                // `page_load_stable` (all platforms) gates both:
                //   • Setting `had_good_title = true` — prevents arming
                //     before the page has fully loaded after any navigation.
                //   • The CrashDetect fire — prevents false positives while
                //     the page is still loading (title="" is normal mid-load).
                //
                // This handles two distinct cases uniformly:
                //   • macOS WKWebView: title="" during EVERY SPA navigation
                //     (not just after a real crash) — the gate prevents
                //     false-positive CrashDetect fires during normal thread
                //     navigation.
                //   • Linux WebKitGTK: title="" during `window.location.reload()`
                //     (e.g. appearance toggle) — the gate prevents a false-
                //     positive because `on_navigation` resets `page_load_stable`
                //     to `false` before the reload and `on_page_load::Finished`
                //     re-arms it once the page is stable again.
                // ---------------------------------------------------------
                // Only count a title as "good" once a real messenger.com
                // navigation has been allowed.  The loading.html splash page
                // title ("Messenger X") also contains "Messenger", so without
                // this guard it would arm the crash detector — causing a false-
                // positive CrashDetect when the title briefly clears during the
                // initial navigation.
                //
                // Recovery: if `on_page_load::Finished` was not received (e.g.,
                // WebKitGTK SPA thread navigation may not fire Finished), a good
                // Messenger title re-arms `page_load_stable` so CrashDetect is
                // not permanently disarmed on Linux after the first SPA nav.
                if title.contains("Messenger")
                    && !title.trim().is_empty()
                    && messenger_com_navigated
                        .load(std::sync::atomic::Ordering::Relaxed)
                    && !page_load_stable.load(std::sync::atomic::Ordering::Relaxed)
                {
                    page_load_stable.store(true, std::sync::atomic::Ordering::Relaxed);
                    if let Ok(mut stable_since) = crash_stable_since.lock() {
                        *stable_since = Some(std::time::Instant::now());
                    }
                    log::info!(
                        "[MessengerX][CrashDetect] page_load_stable=true \
                         (good-title recovery — on_page_load::Finished not received)"
                    );
                }
                if title.contains("Messenger")
                    && !title.trim().is_empty()
                    && messenger_com_navigated
                        .load(std::sync::atomic::Ordering::Relaxed)
                    && page_load_stable.load(std::sync::atomic::Ordering::Relaxed)
                {
                    had_good_title.store(true, std::sync::atomic::Ordering::Relaxed);
                }

                const MAX_CRASH_RELOADS: u32 = 3;
                // `page_load_stable` must be true (page fully loaded) before
                // CrashDetect fires.  This prevents false positives while the
                // page is loading after any navigation or reload on all platforms.
                if title.trim().is_empty()
                    && had_good_title.load(std::sync::atomic::Ordering::Relaxed)
                    && page_load_stable.load(std::sync::atomic::Ordering::Relaxed)
                {
                    let stable_for = crash_stable_since
                        .lock()
                        .ok()
                        .and_then(|stable_since| *stable_since)
                        .map(|stable_since| stable_since.elapsed());
                    let old = crash_reload_count.load(std::sync::atomic::Ordering::Relaxed);
                    let retained_count = crash_count_before_next_attempt(old, stable_for);
                    if retained_count != old {
                        crash_reload_count.store(retained_count, std::sync::atomic::Ordering::Relaxed);
                        log::info!(
                            "[MessengerX][CrashDetect] crash_reload_count reset after \
                             30s uninterrupted stability (was {old})"
                        );
                    }
                    if let Ok(mut stable_since) = crash_stable_since.lock() {
                        *stable_since = None;
                    }
                    let prev_count =
                        crash_reload_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if prev_count < MAX_CRASH_RELOADS {
                        log::warn!(
                            "[MessengerX][CrashDetect] WebKitWebProcess crash suspected \
                             (title became empty after successful load). \
                             Scheduling auto-reload {}/{MAX_CRASH_RELOADS}.",
                            prev_count + 1,
                        );
                        // Reset so the next reload doesn't immediately re-trigger.
                        had_good_title.store(false, std::sync::atomic::Ordering::Relaxed);
                        // Activate the post-crash fbsbx proxy block so that the
                        // maw_proxy_page navigation (which triggers the GStreamer
                        // NULL-pointer deref) is suppressed on the reloaded page.
                        post_crash_proxy_block.store(true, std::sync::atomic::Ordering::Relaxed);
                        // Clear the persisted last URL so Messenger does not
                        // auto-redirect back to the problematic thread after reload.
                        last_url_writes.invalidate();
                        let app_handle_for_clear = crash_app_handle.clone();
                        let last_url_writes_for_clear = last_url_writes.clone();
                        std::thread::spawn(move || {
                            let Ok(_guard) = last_url_writes_for_clear.lock.lock() else {
                                log::warn!(
                                    "[MessengerX][CrashDetect] Last-URL write lock poisoned"
                                );
                                return;
                            };
                            commands::clear_last_messenger_url(app_handle_for_clear);
                        });
                        let wv = webview_window.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(std::time::Duration::from_secs(2));
                            match url::Url::parse("https://www.messenger.com/") {
                                Ok(u) => {
                                    if let Err(e) = wv.navigate(u) {
                                        log::warn!(
                                            "[MessengerX][CrashDetect] navigate() failed: {e}"
                                        );
                                    }
                                }
                                Err(e) => {
                                    log::warn!("[MessengerX][CrashDetect] URL parse failed: {e}");
                                }
                            }
                        });
                    } else {
                        // Reset had_good_title (all platforms) so that
                        // subsequent empty-title events — whether from a
                        // real crash before the recovery page sets its
                        // title (Linux: GStreamer crash mid-load) or from
                        // a macOS SPA navigation — do not immediately
                        // re-trigger this else branch, creating an
                        // infinite navigate-to-root loop.
                        had_good_title.store(false, std::sync::atomic::Ordering::Relaxed);
                        log::warn!(
                            "[MessengerX][CrashDetect] Max crash reloads ({MAX_CRASH_RELOADS}) \
                              reached — navigating to messenger.com root to restore usability."
                        );
                        // Navigate to root so the user is not left with a
                        // blank / crashed window.  We do not increment the
                        // reload counter here — this is a recovery navigation,
                        // not another crash-triggered reload.
                        let wv = webview_window.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(std::time::Duration::from_secs(2));
                            match url::Url::parse("https://www.messenger.com/") {
                                Ok(u) => {
                                    if let Err(e) = wv.navigate(u) {
                                        log::warn!(
                                            "[MessengerX][CrashDetect] recovery navigate() \
                                             failed: {e}"
                                        );
                                    }
                                }
                                Err(e) => {
                                    log::warn!(
                                        "[MessengerX][CrashDetect] recovery URL parse \
                                         failed: {e}"
                                    );
                                }
                            }
                        });
                    }
                }
            }
        })
        // ------------------------------------------------------------------
        // Phase K: page-load timing hook.
        //
        // Logs `Started` (first byte / navigation committed) and `Finished`
        // (DOMContentLoaded equivalent) with milliseconds since app launch.
        // This lets us pinpoint which phase accounts for the 27-second white-
        // screen gap observed on Win11 (WebView2 boot timing diagnostic).
        //
         // `Finished` for www.messenger.com additionally marks
         // `page_load_stable = true` so the CrashDetect gate is re-armed
         // only after the page has fully settled (all platforms).
         //
         // On `Finished` we also clear `post_crash_proxy_block` so that the
         // fbsbx.com maw_proxy_page block (set on crash) is lifted once the
         // reloaded Messenger page has successfully finished loading.  Without
         // this clear the block is session-permanent: GIF picker and video
         // thumbnails break for the rest of the session after any crash.
         // ------------------------------------------------------------------
         .on_page_load({
             let page_load_stable_pl = page_load_stable.clone();
             let post_crash_proxy_block_pl = post_crash_proxy_block.clone();
             let crash_stable_since_pl = crash_stable_since.clone();
             move |_webview_window, payload| {
                 use tauri::webview::PageLoadEvent;
                 let event_str = match payload.event() {
                     PageLoadEvent::Started => "Started",
                     PageLoadEvent::Finished => "Finished",
                 };
                 log::info!(
                     "[MessengerX][PageLoad] event={event_str} url={} t={}ms",
                     payload.url(),
                     setup_started.elapsed().as_millis(),
                 );
                 // All platforms: re-arm the crash-detect stable flag once the
                 // page has finished loading for messenger.com.  Also clear the
                 // post-crash proxy block so GIF/video paths are restored.
                 if matches!(payload.event(), PageLoadEvent::Finished) {
                     let host = payload.url().host_str().unwrap_or("");
                     if host == "www.messenger.com" {
                         page_load_stable_pl.store(true, std::sync::atomic::Ordering::Relaxed);
                         if let Ok(mut stable_since) = crash_stable_since_pl.lock() {
                             *stable_since = Some(std::time::Instant::now());
                         }
                         log::info!(
                             "[MessengerX][CrashDetect] page_load_stable=true (Finished, \
                              www.messenger.com)"
                         );
                         if post_crash_proxy_block_pl
                             .load(std::sync::atomic::Ordering::Relaxed)
                         {
                             post_crash_proxy_block_pl
                                 .store(false, std::sync::atomic::Ordering::Relaxed);
                             log::info!(
                                 "[MessengerX][CrashDetect] post_crash_proxy_block cleared \
                                  (page loaded successfully after crash)"
                             );
                         }
                     }
                 }
             }
         })
        // Navigation policy: allow Messenger / Facebook CDN domains;
        // open everything else in the system browser.
        .on_navigation({
            let post_crash_proxy_block = post_crash_proxy_block.clone();
            let messenger_com_navigated_nav = messenger_com_navigated.clone();
            let page_load_stable_nav = page_load_stable.clone();
            let crash_stable_since_nav = crash_stable_since.clone();
            let last_url_writes_nav = last_url_writes.clone();
            move |url| {
                let scheme = url.scheme();
                // Pass through non-HTTP schemes (blob:, data:, about:, tauri:, etc.).
                if scheme != "http" && scheme != "https" {
                    return true;
                }

                let host = url.host_str().unwrap_or("");

                // Pass through Tauri's own local asset server (tauri.localhost on
                // Windows / WebView2).  It uses the http scheme, so the scheme
                // check above does not catch it, and it must never be treated as
                // an external URL or opened in the system browser.
                if host == "tauri.localhost" || host == "localhost" {
                    return true;
                }
                log::info!(
                    "[MessengerX] on_navigation: host={host} url={url} t={}ms",
                    setup_started.elapsed().as_millis()
                );

                // Arm crash detection once a www.messenger.com navigation has
                // been allowed by the policy callback.  This prevents the
                // loading.html splash title ("Messenger X") from falsely
                // arming `had_good_title` before the SPA has actually loaded.
                if host == "www.messenger.com" {
                    messenger_com_navigated_nav
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    // Mark the page as not yet stable so that a transient
                    // title="" during the load (macOS SPA navigation or Linux
                    // window.location.reload()) doesn't trigger CrashDetect.
                    // Stability is restored by on_page_load::Finished.
                    page_load_stable_nav.store(false, std::sync::atomic::Ordering::Relaxed);
                    if let Ok(mut stable_since) = crash_stable_since_nav.lock() {
                        *stable_since = None;
                    }
                }

                // Post-crash fbsbx proxy block (Linux only).
                //
                // After a confirmed WebKitWebProcess crash the maw_proxy_page on
                // www.fbsbx.com is the likely trigger of the GStreamer NULL-pointer
                // deref (autoaudiosink not found → media pipeline teardown crash).
                // Blocking this one navigation on the reloaded page suppresses the
                // crash loop while still allowing all other fbsbx.com content.
                // The block is only active when `post_crash_proxy_block` was set
                // true by CrashDetect — it is never active during normal startup.
                if cfg!(target_os = "linux")
                    && post_crash_proxy_block.load(std::sync::atomic::Ordering::Relaxed)
                    && host == "www.fbsbx.com"
                    && url.path().starts_with("/maw_proxy_page")
                {
                    log::warn!(
                        "[MessengerX][CrashDetect] Blocking post-crash fbsbx maw_proxy_page \
                     navigation to suppress GStreamer crash loop: {url}"
                    );
                    return false;
                }

                // Handle Facebook's link shim: l.facebook.com/l.php?u=EXTERNAL_URL
                // Messenger wraps all external links in this shim — so `on_navigation`
                // sees a facebook.com URL instead of the real destination.  We extract
                // the actual URL from the `u` query param and open it in the system browser.
                if (host == "l.facebook.com" || host == "l.messenger.com") && url.path() == "/l.php"
                {
                    if let Some(actual_url) = resolve_facebook_shim_url(url) {
                        log::info!(
                            "[MessengerX] Link shim resolved — opening real URL: {actual_url}"
                        );
                        let handle = nav_app_handle.clone();
                        std::thread::spawn(move || {
                            use tauri_plugin_opener::OpenerExt;
                            if let Err(e) = handle.opener().open_url(&actual_url, None::<&str>) {
                                log::warn!(
                                    "[MessengerX] Failed to open link-shim URL {actual_url}: {e}"
                                );
                            }
                        });
                        return false;
                    }
                    // A `u` param that failed validation must not reach the
                    // opener — if present but not an http(s) URL, block the
                    // navigation outright.
                    if url.query_pairs().any(|(k, _)| k == "u") {
                        log::warn!(
                            "[MessengerX] Link shim with unsuitable `u` param — blocking navigation: {url}"
                        );
                        return false;
                    }
                    // No `u` param — this is likely a Messenger OAuth / login
                    // cookie redirect (NOT an external link shim).  Let it
                    // navigate inside the WebView so the login flow can complete.
                }

                // Facebook profile pages (e.g. /username or /profile.php) must
                // open in the system browser, not inside the WebView. Paths that
                // stay in-app are defined by `is_facebook_in_app_path` (including
                // group calls, login/oauth flows, and two-step verification).
                if host == "facebook.com" || host.ends_with(".facebook.com") {
                    let path = url.path();
                    if !is_facebook_in_app_path(path) {
                        let url_str = url.to_string();
                        log::info!(
                            "[MessengerX][Navigation] Blocking Facebook profile page — opening externally: {url_str}"
                        );
                        let handle = nav_app_handle.clone();
                        std::thread::spawn(move || {
                            use tauri_plugin_opener::OpenerExt;
                            if let Err(e) = handle.opener().open_url(&url_str, None::<&str>) {
                                log::warn!("[MessengerX] Failed to open Facebook profile URL {url_str}: {e}");
                            }
                        });
                        return false;
                    }
                }

                // Google domains are required for the Facebook login reCAPTCHA flow:
                // Facebook redirects to accounts.google.com / recaptcha.google.com
                // during login verification.  These pages must render inside the
                // WebView (where session cookies exist) — opening them in the system
                // browser breaks the flow because the browser has no session context.
                const ALLOWED: &[&str] = &[
                    "messenger.com",
                    "facebook.com",
                    "fbcdn.net",
                    "fbsbx.com",
                    // Google auth & reCAPTCHA (needed for FB login verification)
                    "google.com",
                    "gstatic.com",
                    "recaptcha.net",
                ];
                let is_allowed = ALLOWED
                    .iter()
                    .any(|&d| host == d || host.ends_with(&format!(".{d}")));

                if !is_allowed {
                    let url_str = url.to_string();
                    let handle = nav_app_handle.clone();
                    // Open in system browser on a background thread so we don't
                    // block the navigation callback.
                    std::thread::spawn(move || {
                        use tauri_plugin_opener::OpenerExt;
                        if let Err(e) = handle.opener().open_url(&url_str, None::<&str>) {
                            log::warn!("[MessengerX] Failed to open external URL {url_str}: {e}");
                        }
                    });
                    return false;
                }

                // Persist the last concrete Messenger thread URL and restore it
                // on the next startup.  Win11/WebView2 currently spends ~27s on
                // the root `https://www.messenger.com/` SPA redirect before it
                // navigates to the thread; starting directly at the last thread
                // avoids that blank-window phase.
                if host == "www.messenger.com"
                    && (url.path().starts_with("/t/") || url.path().starts_with("/e2ee/t/"))
                {
                    // Skip e2ee thread URLs for persistence — on restart they
                    // cause empty-title → crash-detect → reload loops because
                    // WKWebView processes e2ee threads asynchronously and emits
                    // a blank title during initial load, which the crash detector
                    // misinterprets as a WebKitWebProcess crash.
                    if !url.path().starts_with("/e2ee/") {
                        let handle = nav_app_handle.clone();
                        let url_str = url.to_string();
                        let write_token = last_url_writes_nav.token();
                        let last_url_writes = last_url_writes_nav.clone();
                        std::thread::spawn(move || {
                            let Ok(_guard) = last_url_writes.lock.lock() else {
                                log::warn!("[MessengerX][Boot] Last-URL write lock poisoned");
                                return;
                            };
                            if !last_url_writes.is_current(write_token) {
                                log::debug!(
                                    "[MessengerX][Boot] skipped stale last-URL write: {url_str}"
                                );
                                return;
                            }
                            let mut s = services::auth::load_settings(&handle).unwrap_or_default();
                            if s.last_messenger_url.as_deref() == Some(url_str.as_str()) {
                                return;
                            }
                            s.last_messenger_url = Some(url_str.clone());
                            if let Err(e) = services::auth::save_settings(&handle, &s) {
                                log::warn!("[MessengerX][Boot] Failed to persist last URL: {e}");
                            } else {
                                log::info!("[MessengerX][Boot] persisted last URL: {url_str}");
                            }
                        });
                    }
                }

                // Phase M trace: explicit accept verdict so the count of
                // accept-vs-block decisions during boot can be tallied
                // straight from the log without inferring from absence.
                log::debug!(
                    "[MessengerX][Boot][Trace] on_navigation accept host={host} t={}ms",
                    setup_started.elapsed().as_millis()
                );
                true
            }
        })
        // ------------------------------------------------------------------
        // Issue #27 Fix A: Download handler with reveal-on-finish.
        //
        // Without this handler WKWebView/WebKitGTK/WebView2 silently save
        // files to a platform default directory with no UI.  We intercept
        // every download:
        //   • Requested — set destination to the system Downloads directory
        //     so the file goes to a predictable, user-accessible location.
        //     Add a numeric suffix if the path already exists (avoids
        //     NSURLErrorDomain -3000 on repeated downloads of the same file).
        //   • Finished  — send a silent system notification with the saved
        //     filename so the user knows the download completed.
        //
        // IMPORTANT: on macOS, `on_download` runs on the MAIN THREAD.
        // DO NOT call `blocking_save_file()` here — it deadlocks WKWebView's
        // download completion handler (nested NSSavePanel modal run loop).
        //
        // macOS note: `DownloadEvent::Finished.path` is always `None` due to
        // WKWebView API constraints.  We store the final path in `Arc<Mutex>`
        // from the Requested handler and use it in Finished.
        // ------------------------------------------------------------------
        .on_download({
            let download_dest: std::sync::Arc<
                std::sync::Mutex<Option<std::path::PathBuf>>,
            > = std::sync::Arc::new(std::sync::Mutex::new(None));
            let notify_handle = dl_app_handle.clone();
            move |_webview, event| {
                match event {
                    tauri::webview::DownloadEvent::Requested { url, destination } => {
                        // WRY pre-fills `destination` with the HTTP
                        // Content-Disposition `suggestedFilename` (macOS) or
                        // a path derived from the URL (Windows/Linux).
                        // Extract the filename stem from it; fall back to
                        // deriving from the URL path if the destination is
                        // empty or has no meaningful filename.
                        let fallback_name = url
                            .path_segments()
                            .and_then(|mut seg| seg.next_back())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("download")
                            .to_string();

                        let base_name = destination
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|n| !n.is_empty() && *n != "download")
                            .unwrap_or(&fallback_name)
                            .to_string();

                        let downloads = dirs::download_dir().unwrap_or_else(|| {
                            std::env::temp_dir()
                        });

                        // Append a numeric suffix if the file already exists
                        // (e.g. "photo.jpg" → "photo (2).jpg").
                        let save_path = {
                            let mut candidate = downloads.join(&base_name);
                            if candidate.exists() {
                                let (stem, ext) = base_name
                                    .rfind('.')
                                    .map(|i| {
                                        (&base_name[..i], &base_name[i..])
                                    })
                                    .unwrap_or((base_name.as_str(), ""));
                                let mut n: u32 = 2;
                                loop {
                                    candidate = downloads.join(format!(
                                        "{stem} ({n}){ext}"
                                    ));
                                    if !candidate.exists() {
                                        break;
                                    }
                                    n = n.saturating_add(1);
                                }
                            }
                            candidate
                        };

                        log::info!(
                            "[MessengerX][Download] Requested url={url} \
                             base={base_name:?} path={save_path:?}"
                        );

                        *destination = save_path.clone();
                        if let Ok(mut guard) = download_dest.lock() {
                            *guard = Some(save_path);
                        }
                        true
                    }
                    tauri::webview::DownloadEvent::Finished { url, path, success } => {
                        let stored = download_dest.lock().ok().and_then(|g| g.clone());
                        let effective_path = path.or(stored);
                        let filename = effective_path
                            .as_ref()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or("download");

                        log::info!(
                            "[MessengerX][Download] Finished url={url} \
                             file={filename} success={success}"
                        );

                        if success {
                            let body =
                                format!("Saved to Downloads — {filename}");
                            let h = notify_handle.clone();
                            // Spawn on a background thread — on macOS dev
                            // mode show_notification spawns the debug .app
                            // bundle as a subprocess (~4 s), which would
                            // beachball if called on the main thread here.
                            std::thread::spawn(move || {
                                let _ = crate::services::notification::show_notification(
                                    &h,
                                    "Messenger X",
                                    &body,
                                    "download",
                                    true,
                                    "download-finished",
                                );
                            });
                        }
                        true
                    }
                _ => true,
            }
        }
        })
        // ------------------------------------------------------------------
        // on_new_window — allow Messenger/Facebook popup windows (e.g. video
        // and audio call UI) to open as native Tauri windows.
        //
        // Background: WRY does not install a `createWebViewWith` UI delegate by
        // default, so any `window.open()` call that survives the JS
        // WINDOW_OPEN_OVERRIDE_SCRIPT and reaches the native layer is silently
        // dropped on WKWebView.  For Messenger call UI the site opens the call
        // widget in a popup on messenger.com / facebook.com — which our JS
        // override correctly allows through to `_originalOpen`.  Without this
        // handler those calls are lost and no video/audio call window appears.
        //
        // Security: only messenger.com / facebook.com / fbcdn.net URLs are
        // allowed.  Anything else is denied here; the JS override already
        // routes external URLs to the system browser before they even reach
        // this native handler.
        //
        // Cross-platform notes:
        //   macOS  — `.window_features(features)` propagates the parent's
        //            `WKWebViewConfiguration`, which shares the session store
        //            (cookies + storage) so the popup is authenticated.
        //   Linux  — `.window_features(features)` sets `related_view` so the
        //            new WebKitGTK WebView shares the same WebContext.
        //   Windows — `.window_features(features)` ties the popup to the same
        //            WebView2 environment (shared cookies / session).
        // ------------------------------------------------------------------
        .on_new_window({
            move |url, features| {
                let host = url.host_str().unwrap_or("");
                let allowed = host == "messenger.com"
                    || host.ends_with(".messenger.com")
                    || host == "facebook.com"
                    || host.ends_with(".facebook.com")
                    || host == "fbcdn.net"
                    || host.ends_with(".fbcdn.net");

                if !allowed {
                    log::info!(
                        "[MessengerX][Popup] Denied popup for non-FB url={}",
                        url.as_str()
                    );
                    return tauri::webview::NewWindowResponse::Deny;
                }

                // Link-shim policy mirrors the JS window.open override:
                // valid shims resolve to the real destination and open THAT
                // in the system browser, shims whose `u` is missing or not
                // http(s) are denied (never embedded), so a popup cannot be
                // used to bypass the on_navigation scheme validation.
                if let Some(denied) = popup_shim_decision(&url, &popup_app_handle) {
                    return denied;
                }

                let label = format!(
                    "popup-{}",
                    POPUP_WINDOW_COUNTER
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                );

                log::info!(
                    "[MessengerX][Popup] Opening popup label={label} url={}",
                    url.as_str()
                );

                // Clone the app handle so the nested on_new_window handler
                // (call UI popup opened from within the participant-selection
                // popup) can also create a Tauri window.
                let nested_app = popup_app_handle.clone();

                // Use the URL directly so the new window loads the call page.
                let target_url = tauri::WebviewUrl::External(url.clone());
                let builder = tauri::WebviewWindowBuilder::new(
                    &popup_app_handle,
                    &label,
                    target_url,
                )
                // Propagates parent's WKWebViewConfiguration / WebContext /
                // WebView2 environment so cookies and session are shared.
                .window_features(features)
                .title("Messenger X")
                .inner_size(960.0, 640.0)
                .resizable(true)
                // Must match the main window UA — Messenger checks the UA
                // string on the call page and blocks non-Chrome browsers.
                // E2EE calls open on facebook.com via this path (non-blank
                // window.open), so this is critical for e2ee call support.
                .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36")
                // Inject browser-compat shims so the call page has access to
                // window.chrome, RTCPeerConnection, navigator.mediaDevices and
                // the permissions.query override that returns 'granted'.
                .initialization_script(NOTIFICATION_OVERRIDE_SCRIPT)
                .initialization_script(CALL_COMPAT_SCRIPT)
                .initialization_script(CALL_BUTTON_UNLOCK_SCRIPT)
                // Keep the title bar in sync with what the page reports.
                .on_document_title_changed(|window, title| {
                    let _ = window.set_title(&title);
                })
                // Handle nested window.open() calls from within this popup.
                // Messenger's participant-selection dialog opens the actual
                // call UI as a second popup via window.open(); without this
                // handler WKWebView/WebKitGTK silently drops it.
                .on_new_window(move |nested_url, nested_features| {
                    let host = nested_url.host_str().unwrap_or("");
                    let allowed = host == "messenger.com"
                        || host.ends_with(".messenger.com")
                        || host == "facebook.com"
                        || host.ends_with(".facebook.com")
                        || host == "fbcdn.net"
                        || host.ends_with(".fbcdn.net");

                    if !allowed {
                        log::info!(
                            "[MessengerX][Popup][Nested] Denied non-FB url={}",
                            nested_url.as_str()
                        );
                        return tauri::webview::NewWindowResponse::Deny;
                    }

                    // Link-shim policy for nested popups — mirrors the JS
                    // window.open override and the outer on_new_window
                    // handler; see `popup_shim_decision`.
                    if let Some(denied) = popup_shim_decision(&nested_url, &nested_app) {
                        return denied;
                    }

                    let nested_label = format!(
                        "popup-{}",
                        POPUP_WINDOW_COUNTER
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    );
                    log::info!(
                        "[MessengerX][Popup][Nested] Opening call window label={nested_label} url={}",
                        nested_url.as_str()
                    );

                    let nested_target =
                        tauri::WebviewUrl::External(nested_url.clone());
                    let nested_builder = tauri::WebviewWindowBuilder::new(
                        &nested_app,
                        &nested_label,
                        nested_target,
                    )
                    .window_features(nested_features)
                    .title("Messenger X — Call")
                    .inner_size(960.0, 640.0)
                    .resizable(true)
                    .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36")
                    .initialization_script(NOTIFICATION_OVERRIDE_SCRIPT)
                    .initialization_script(CALL_COMPAT_SCRIPT)
                    .initialization_script(CALL_BUTTON_UNLOCK_SCRIPT)
                    .on_document_title_changed(|w, t| {
                        let _ = w.set_title(&t);
                    });

                    match nested_builder.build() {
                        Ok(w) => tauri::webview::NewWindowResponse::Create { window: w },
                        Err(e) => {
                            log::warn!(
                                "[MessengerX][Popup][Nested] Failed to build call window label={nested_label}: {e}"
                            );
                            tauri::webview::NewWindowResponse::Deny
                        }
                    }
                });

                match builder.build() {
                    Ok(window) => tauri::webview::NewWindowResponse::Create { window },
                    Err(e) => {
                        log::warn!(
                            "[MessengerX][Popup] Failed to build popup window label={label}: {e}"
                        );
                        tauri::webview::NewWindowResponse::Deny
                    }
                }
            }
        })
        .build()?;

    // Linux/WebKitGTK platform fixes: allow third-party cookies (Messenger's
    // E2EE `fbsbx.com` iframe GIF picker requires them) and replace the
    // MIME-only file chooser with one that always offers an "All files" filter.
    #[cfg(target_os = "linux")]
    linux_webkit::configure_webview(&webview);

    log::info!(
        "[MessengerX][Boot] webview window built (online={is_online}, t={}ms)",
        setup_started.elapsed().as_millis()
    );
    log::info!(
        "[MessengerX][Boot][Trace] WebviewWindowBuilder.build elapsed={}ms",
        webview_build_started.elapsed().as_millis()
    );

    // ------------------------------------------------------------------
    // 4a-loading. If we started with the local loading.html splash page,
    //   navigate to the real messenger.com URL now in a background thread.
    //
    //   A short delay (100 ms) gives the WebView time to paint the spinner
    //   before we trigger the network navigation.  Without the delay, the
    //   navigate() call races with the initial paint and the spinner may
    //   never be visible.  100 ms is imperceptible to the user but long
    //   enough for the compositor to flush the first frame.
    // ------------------------------------------------------------------
    if let Some(target_url) = navigate_after_build {
        let navigate_webview = webview.clone();
        log::info!(
            "[MessengerX][Boot] scheduling navigate to {target_url} after 100ms splash delay"
        );
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if let Err(e) = navigate_webview.navigate(target_url) {
                log::warn!("[MessengerX][Boot] post-build navigate failed: {e}");
            }
        });
    }

    // ------------------------------------------------------------------
    // 4b. Apply persisted zoom level via the native WebView API.
    //     This scales the entire viewport (not just body content), so the
    //     page layout fills the window correctly at all zoom levels.
    // ------------------------------------------------------------------
    if (zoom_level - 1.0).abs() > f64::EPSILON {
        if let Err(e) = webview.set_zoom(zoom_level) {
            log::warn!("[MessengerX] Failed to apply initial zoom {zoom_level}: {e}");
        }
    }

    // Apply initial window chrome theme (title bar / decorations) based on
    // the saved appearance setting.  `None` = follow OS (system default).
    {
        let chrome_theme = match settings.appearance.as_str() {
            "dark" => Some(tauri::Theme::Dark),
            "light" => Some(tauri::Theme::Light),
            _ => None,
        };
        if let Err(e) = webview.set_theme(chrome_theme) {
            log::warn!("[MessengerX] Failed to apply initial window theme: {e}");
        }
    }

    // ------------------------------------------------------------------
    // 4c. macOS close-button behaviour: hide the window instead of quitting.
    //     On macOS, clicking the red traffic-light close button is expected
    //     to hide the window (app stays in the Dock / app menu).  The user
    //     quits explicitly via Messenger X → Quit (⌘Q).
    //     Windows and Linux keep the default behaviour (close = quit).
    // ------------------------------------------------------------------
    #[cfg(target_os = "macos")]
    {
        let close_webview = webview.clone();
        webview.on_window_event(move |event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = close_webview.hide();
            }
        });
    }

    // ------------------------------------------------------------------
    // 4c-2. Cross-platform: reset notification guard when the window gains
    //       focus AND the unread count is 0 (messages already read).
    //
    //       Guard: we only reset when count == 0.  If count > 0 the user
    //       has NOT yet read the pending messages; resetting to Idle here
    //       would cause a duplicate notification on the next polling tick.
    //
    //       This also filters spurious WebView2 focus events on Windows
    //       (H2-variant), where the runtime fires Focused(true) ~8x per
    //       99 s without any user interaction.  Those events arrive while
    //       count is still > 0, so the count guard silently skips them
    //       and prevents erroneous notification re-fires.
    //
    //       When count == 0 and the window is truly focused (user has seen
    //       the messages), resetting to Idle is correct: it ensures the
    //       NEXT new message always triggers a notification immediately
    //       rather than waiting for the 7-second ZeroPending→Idle timer.
    // ------------------------------------------------------------------
    {
        webview.on_window_event(move |event| {
            if let tauri::WindowEvent::Focused(true) = event {
                use std::sync::atomic::Ordering;
                let current_count = crate::commands::LAST_UNREAD_COUNT.load(Ordering::SeqCst);
                if current_count > 0 && current_count != u32::MAX {
                    // Messages still unread — do NOT reset; a real focus would be
                    // handled via the ZeroPending→Idle path once count drops to 0.
                    log::debug!(
                        "[MessengerX][Notification] Focused(true) with count={} — skip reset (messages unread or spurious event)",
                        current_count
                    );
                    return;
                }
                if let Ok(mut state) = crate::commands::NOTIF_STATE.lock() {
                    if *state == crate::commands::NotifState::Idle {
                        // Already idle — no-op, avoid log spam from repeated events.
                        return;
                    }
                    *state = crate::commands::NotifState::Idle;
                }
                log::info!(
                    "[MessengerX][Notification] Window gained focus (count=0) — notification state reset to Idle"
                );
            }
        });
    }

    // ------------------------------------------------------------------
    // 4d. Linux: push real OS-focus state into the Visibility API shim.
    //     WebKitGTK does not update document.visibilityState when the GTK
    //     window is iconified, so Messenger never fires notifications.
    //
    //     Two complementary paths cover different WM behaviours:
    //     (a) WindowEvent::Focused – fires immediately on WMs that emit a
    //         focus-change event when the window loses or gains focus (e.g.
    //         GNOME/Mutter, KDE/KWin).
    //     (b) window-state poll – a 500 ms background thread that derives the
    //         effective notification-visible state from `is_focused()` AND
    //         `!is_minimized()`. This covers WMs (e.g. Linux Mint / Muffin)
    //         that do NOT reliably emit a Focused(false) event on iconify.
    //         __messengerx_set_visible is idempotent, so double-calling from
    //         both paths is harmless.
    // ------------------------------------------------------------------
    #[cfg(target_os = "linux")]
    {
        // Path (a): focus events (fast path, most WMs).
        let vis_webview = webview.clone();
        webview.on_window_event(move |event| {
            if let tauri::WindowEvent::Focused(focused) = event {
                log::info!("[MessengerX][Visibility] WindowEvent::Focused({focused})");
                let js = if *focused {
                    "window.__messengerx_set_visible?.(true, 'window-event-focused')"
                } else {
                    "window.__messengerx_set_visible?.(false, 'window-event-blurred')"
                };
                if let Err(e) = vis_webview.eval(js) {
                    log::warn!(
                        "[MessengerX][Visibility] Failed to eval focus-event visibility sync: {e}"
                    );
                }
            }
        });

        // Path (b): derive effective visibility from focused + minimized state.
        // This covers WMs that skip Focused events on iconify/backgrounding
        // (e.g. Linux Mint / Muffin). The loop exits automatically when the
        // window is destroyed (window-state query returns Err), which Tauri
        // guarantees on app shutdown before the process exits, so no JoinHandle
        // or explicit cancellation token is needed.
        let poll_webview = webview.clone();
        std::thread::spawn(move || {
            let Ok(initially_focused) = poll_webview.is_focused() else {
                log::info!(
                    "[MessengerX][Visibility] Poll thread exiting before start: is_focused() unavailable"
                );
                return;
            };
            let Ok(initially_minimized) = poll_webview.is_minimized() else {
                log::info!(
                    "[MessengerX][Visibility] Poll thread exiting before start: is_minimized() unavailable"
                );
                return;
            };
            let mut was_visible = initially_focused && !initially_minimized;
            // Track minimized state separately so that LAST_RESTORED_FROM_MINIMIZED_SECS
            // is only stamped on a genuine minimize→restore transition.  Without this,
            // Cinnamon/Muffin XUrgency blinks (triggered by request_user_attention) flip
            // is_focused true/false rapidly; the poll thread would see a not-visible→visible
            // edge on every blink and keep re-stamping, holding came_from_background=true
            // across many seconds and allowing sig_changed to fire 4+ duplicate notifications
            // from a single group message.
            let mut was_minimized = initially_minimized;
            log::info!(
                "[MessengerX][Visibility] Poll thread started: focused={} minimized={} visible={}",
                initially_focused,
                initially_minimized,
                was_visible
            );

            loop {
                std::thread::sleep(std::time::Duration::from_millis(
                    WINDOW_STATE_POLL_INTERVAL_MS,
                ));
                let Ok(is_focused) = poll_webview.is_focused() else {
                    log::info!(
                        "[MessengerX][Visibility] Poll thread exiting: is_focused() unavailable"
                    );
                    break;
                };
                let Ok(is_minimized) = poll_webview.is_minimized() else {
                    log::info!(
                        "[MessengerX][Visibility] Poll thread exiting: is_minimized() unavailable"
                    );
                    break;
                };
                let is_visible = is_focused && !is_minimized;
                if is_visible != was_visible {
                    // Fix 1: stamp the restore-from-minimized timestamp so that
                    // update_unread_count_core can detect the came_from_background
                    // condition within RESTORE_GRACE_SECS.
                    // Guard: only stamp when the window was actually minimized before
                    // this transition.  Cinnamon XUrgency blinks produce rapid
                    // not-focused→focused edges WITHOUT a preceding minimize; stamping
                    // on those would hold came_from_background=true through the entire
                    // blink sequence and let sig_changed fire duplicate notifications.
                    if is_visible && !was_visible && was_minimized {
                        let restore_ts = crate::commands::now_secs();
                        crate::commands::LAST_RESTORED_FROM_MINIMIZED_SECS
                            .store(restore_ts, std::sync::atomic::Ordering::SeqCst);
                        log::info!(
                            "[MessengerX][Visibility] Window restored from minimized — \
                             stamped LAST_RESTORED_FROM_MINIMIZED_SECS={}",
                            restore_ts
                        );
                    }
                    was_visible = is_visible;
                    log::info!(
                        "[MessengerX][Visibility] Poll state changed: focused={} minimized={} visible={}",
                        is_focused,
                        is_minimized,
                        is_visible
                    );
                    let js = if is_visible {
                        "window.__messengerx_set_visible?.(true, 'poll-focused-unminimized')"
                    } else {
                        "window.__messengerx_set_visible?.(false, 'poll-unfocused-or-minimized')"
                    };
                    if let Err(e) = poll_webview.eval(js) {
                        log::warn!(
                            "[MessengerX][Visibility] Failed to eval poll-based visibility sync: {e}"
                        );
                    }
                }
                // Always update was_minimized so the next iteration knows the true
                // prior minimized state regardless of whether visibility changed.
                was_minimized = is_minimized;
            }
        });
    }

    // ------------------------------------------------------------------
    // 5. Offline fallback: inject cached content or show offline message.
    //    Also starts a reconnect timer that redirects to messenger.com
    //    once connectivity is restored.
    // ------------------------------------------------------------------
    if !is_online {
        let fallback_handle = app.handle().clone();
        let fallback_webview = webview.clone();
        std::thread::spawn(move || {
            // Wait for the local page to render.
            std::thread::sleep(std::time::Duration::from_secs(1));

            // Try to load cached snapshot and inject it.
            let has_cache = if let Ok(Some(snapshot)) =
                services::cache::load_latest_snapshot(&fallback_handle)
            {
                let inject = build_offline_snapshot_inject(&snapshot.html, &offline_banner_text);
                fallback_webview.eval(&inject).is_ok()
            } else {
                false
            };

            if !has_cache {
                // No cached snapshot — update the loading screen.
                let offline_msg = serde_json::to_string(&loading_offline_text).unwrap_or_default();
                let script = format!(
                    "if(document.querySelector('.loading p')){{document.querySelector('.loading p').textContent={};}}",
                    offline_msg
                );
                let _ = fallback_webview.eval(&script);
            }

            // Start reconnect timer: check every 15 s and redirect when online.
            let _ = fallback_webview.eval(
                r#"(function(){
    setInterval(function(){
        var img=new Image();
        img.onload=function(){window.location.href='https://www.messenger.com';};
        img.onerror=function(){};
        img.src='https://static.xx.fbcdn.net/rsrc.php/v4/yJ/r/bWHaFYtfBCe.png?'+Date.now();
    },15000);
})()"#,
            );
        });
    }

    // ------------------------------------------------------------------
    // 6. System tray icon with context menu (Windows / Linux only).
    //    On macOS the tray icon is omitted — all settings live in the
    //    native app menu bar instead (see section 6b below).
    // ------------------------------------------------------------------
    #[cfg(not(target_os = "macos"))]
    if let Some(icon) = app.default_window_icon() {
        use tauri::menu::CheckMenuItemBuilder;

        // Load current autostart state from the OS (may differ from saved).
        let autostart_checked = {
            use tauri_plugin_autostart::ManagerExt;
            app.autolaunch().is_enabled().unwrap_or(settings.autostart)
        };

        // --- Build menu items ---

        // Non-interactive version label at the top of the menu.
        let version_str = format!("v{}", app.package_info().version);
        let version_item = MenuItemBuilder::with_id("app_version", &version_str)
            .enabled(false)
            .build(app)?;

        let show_item = MenuItemBuilder::with_id("tray_show", &tr.tray_show).build(app)?;

        // Toggles
        let stay_logged_in_item =
            CheckMenuItemBuilder::with_id("stay_logged_in", &tr.settings_stay_logged_in)
                .checked(settings.stay_logged_in)
                .build(app)?;

        let notifications_item = CheckMenuItemBuilder::with_id(
            "notifications_enabled",
            &tr.settings_notifications_enabled,
        )
        .checked(settings.notifications_enabled)
        .build(app)?;

        let notification_sound_item =
            CheckMenuItemBuilder::with_id("notification_sound", &tr.settings_notification_sound)
                .checked(settings.notification_sound)
                .build(app)?;

        // Appearance submenu with radio-like CheckMenuItems (System/Dark/Light)
        let appearance_system_item =
            CheckMenuItemBuilder::with_id("appearance_system", &tr.settings_appearance_system)
                .checked(settings.appearance == "system")
                .build(app)?;

        let appearance_dark_item =
            CheckMenuItemBuilder::with_id("appearance_dark", &tr.settings_appearance_dark)
                .checked(settings.appearance == "dark")
                .build(app)?;

        let appearance_light_item =
            CheckMenuItemBuilder::with_id("appearance_light", &tr.settings_appearance_light)
                .checked(settings.appearance == "light")
                .build(app)?;

        let appearance_submenu = SubmenuBuilder::new(app, &tr.settings_appearance)
            .item(&appearance_system_item)
            .item(&appearance_dark_item)
            .item(&appearance_light_item)
            .build()?;

        // Zoom submenu with radio-like CheckMenuItems (60%-120%)
        let zoom_levels: &[(u32, &str)] = &[
            (60, "60%"),
            (70, "70%"),
            (80, "80%"),
            (90, "90%"),
            (100, "100%"),
            (110, "110%"),
            (120, "120%"),
        ];
        let current_zoom_pct = (settings.zoom_level * 100.0).round() as u32;
        let mut zoom_checks: Vec<tauri::menu::CheckMenuItem<tauri::Wry>> = Vec::new();
        for &(pct, label) in zoom_levels {
            let item = CheckMenuItemBuilder::with_id(format!("zoom_{pct}"), label)
                .checked(pct == current_zoom_pct)
                .build(app)?;
            zoom_checks.push(item);
        }

        let mut zoom_builder = SubmenuBuilder::new(app, &tr.settings_zoom_level);
        for item in &zoom_checks {
            zoom_builder = zoom_builder.item(item);
        }
        let zoom_submenu = zoom_builder.build()?;

        // Startup toggles
        let autostart_item = CheckMenuItemBuilder::with_id("autostart", &tr.settings_autostart)
            .checked(autostart_checked)
            .build(app)?;

        let start_minimized_item =
            CheckMenuItemBuilder::with_id("start_minimized", &tr.settings_start_minimized)
                .checked(settings.start_minimized)
                .build(app)?;

        let auto_update_item =
            CheckMenuItemBuilder::with_id("auto_update", &tr.settings_auto_update)
                .checked(settings.auto_update)
                .build(app)?;

        let link_previews_item =
            CheckMenuItemBuilder::with_id("link_previews_enabled", &tr.settings_link_previews)
                .checked(settings.link_previews_enabled)
                .build(app)?;

        // Action items
        let check_update_item =
            MenuItemBuilder::with_id("check_update", &tr.settings_check_update).build(app)?;

        let view_logs_item =
            MenuItemBuilder::with_id("view_logs", &tr.settings_view_logs).build(app)?;

        let clear_logs_item =
            MenuItemBuilder::with_id("clear_logs", &tr.settings_clear_logs).build(app)?;

        let logout_item = MenuItemBuilder::with_id("logout", &tr.settings_logout).build(app)?;

        let quit_item = MenuItemBuilder::with_id("tray_quit", &tr.tray_quit).build(app)?;

        // --- Separators ---
        let sep1 = PredefinedMenuItem::separator(app)?;
        let sep2 = PredefinedMenuItem::separator(app)?;
        let sep3 = PredefinedMenuItem::separator(app)?;
        let sep4 = PredefinedMenuItem::separator(app)?;
        let sep5 = PredefinedMenuItem::separator(app)?;
        let sep6 = PredefinedMenuItem::separator(app)?;

        // --- Assemble tray menu ---
        let tray_menu = MenuBuilder::new(app)
            .item(&version_item)
            .item(&sep1)
            .item(&show_item)
            .item(&sep2)
            .item(&stay_logged_in_item)
            .item(&notifications_item)
            .item(&notification_sound_item)
            .item(&appearance_submenu)
            .item(&sep3)
            .item(&zoom_submenu)
            .item(&sep4)
            .item(&autostart_item)
            .item(&start_minimized_item)
            .item(&auto_update_item)
            .item(&link_previews_item)
            .item(&sep5)
            .item(&check_update_item)
            .item(&view_logs_item)
            .item(&clear_logs_item)
            .item(&sep6)
            .item(&logout_item)
            .separator()
            .item(&quit_item)
            .build()?;

        // --- Clone items for the menu-event closure ---
        let tray_click_handle = app.handle().clone();
        let tray_menu_handle = app.handle().clone();

        let stay_logged_in_c = stay_logged_in_item.clone();
        let notifications_c = notifications_item.clone();
        let notification_sound_c = notification_sound_item.clone();
        let autostart_c = autostart_item.clone();
        let start_minimized_c = start_minimized_item.clone();
        let auto_update_c = auto_update_item.clone();
        let link_previews_c = link_previews_item.clone();
        let zoom_checks_c = zoom_checks.clone();
        let appearance_system_c = appearance_system_item.clone();
        let appearance_dark_c = appearance_dark_item.clone();
        let appearance_light_c = appearance_light_item.clone();

        // Translated strings for update-check notifications.
        let tr_no_update = tr.settings_no_update.clone();
        let tr_update_error = tr.settings_update_error.clone();
        let tr_update_ready = tr.settings_update_ready.clone();
        // Translated strings for the update confirmation dialog.
        let tr_update_dialog_title = tr.settings_update_dialog_title.clone();
        let tr_update_dialog_body = tr.settings_update_dialog_body.clone();
        let tr_update_install_btn = tr.settings_update_install_btn.clone();
        let tr_update_later_btn = tr.settings_update_later_btn.clone();

        match tauri::tray::TrayIconBuilder::with_id("messengerx-tray")
            .icon(icon.clone())
            .tooltip(&tr.tray_tooltip)
            .menu(&tray_menu)
            .show_menu_on_left_click(false)
            .on_tray_icon_event(move |_tray, event| {
                use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    if let Some(window) = tray_click_handle.get_webview_window("main") {
                        let _ = window.show();
                        let _ = window.unminimize();
                        let _ = window.set_focus();
                    }
                }
            })
            .on_menu_event(move |_tray, event| {
                let handle = &tray_menu_handle;
                let id = event.id().as_ref();

                match id {
                    // ---- Show window ----
                    "tray_show" => {
                        if let Some(window) = handle.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                        }
                    }

                    // ---- Toggle: stay logged in ----
                    "stay_logged_in" => {
                        if let Ok(checked) = stay_logged_in_c.is_checked() {
                            let mut s =
                                services::auth::load_settings(handle).unwrap_or_default();
                            s.stay_logged_in = checked;
                            let _ = services::auth::save_settings(handle, &s);
                        }
                    }

                    // ---- Toggle: notifications enabled ----
                    "notifications_enabled" => {
                        if let Ok(checked) = notifications_c.is_checked() {
                            let mut s =
                                services::auth::load_settings(handle).unwrap_or_default();
                            s.notifications_enabled = checked;
                            let _ = services::auth::save_settings(handle, &s);
                        }
                    }

                    // ---- Toggle: notification sound ----
                    "notification_sound" => {
                        if let Ok(checked) = notification_sound_c.is_checked() {
                            let mut s =
                                services::auth::load_settings(handle).unwrap_or_default();
                            s.notification_sound = checked;
                            let _ = services::auth::save_settings(handle, &s);
                        }
                    }

                    // ---- Appearance (radio-like behaviour) ----
                    _ if id.starts_with("appearance_") => {
                        let mode = &id["appearance_".len()..]; // "system", "dark", or "light"
                        // Enforce radio: uncheck all, check selected.
                        let _ = appearance_system_c.set_checked(mode == "system");
                        let _ = appearance_dark_c.set_checked(mode == "dark");
                        let _ = appearance_light_c.set_checked(mode == "light");
                        // Persist.
                        let mut s =
                            services::auth::load_settings(handle).unwrap_or_default();
                        s.appearance = mode.to_string();
                        let _ = services::auth::save_settings(handle, &s);
                        // Apply: store in sessionStorage + reload so the
                        // initialization_script picks up the new value.
                        if let Some(wv) = handle.get_webview_window("main") {
                            let script = format!(
                                "sessionStorage.setItem('__mx_appearance','{}');\
                                 window.location.reload();",
                                mode
                            );
                            if let Err(e) = wv.eval(&script) {
                                log::warn!("[MessengerX][Appearance] eval failed: {e}");
                            }
                            // Update window chrome theme (title bar) immediately.
                            let theme = match mode {
                                "dark" => Some(tauri::Theme::Dark),
                                "light" => Some(tauri::Theme::Light),
                                _ => None,
                            };
                            let _ = wv.set_theme(theme);
                        }
                    }

                    // ---- Toggle: autostart ----
                    "autostart" => {
                        if let Ok(checked) = autostart_c.is_checked() {
                            use tauri_plugin_autostart::ManagerExt;
                            let autolaunch = handle.autolaunch();
                            if checked {
                                let _ = autolaunch.enable();
                            } else {
                                let _ = autolaunch.disable();
                            }
                            let mut s =
                                services::auth::load_settings(handle).unwrap_or_default();
                            s.autostart = checked;
                            let _ = services::auth::save_settings(handle, &s);
                        }
                    }

                    // ---- Toggle: start minimized ----
                    "start_minimized" => {
                        if let Ok(checked) = start_minimized_c.is_checked() {
                            let mut s =
                                services::auth::load_settings(handle).unwrap_or_default();
                            s.start_minimized = checked;
                            let _ = services::auth::save_settings(handle, &s);
                        }
                    }

                    // ---- Toggle: auto-update ----
                    "auto_update" => {
                        if let Ok(checked) = auto_update_c.is_checked() {
                            let mut s =
                                services::auth::load_settings(handle).unwrap_or_default();
                            s.auto_update = checked;
                            let _ = services::auth::save_settings(handle, &s);
                        }
                    }

                    // ---- Toggle: automatic link previews ----
                    "link_previews_enabled" => {
                        if let Ok(checked) = link_previews_c.is_checked() {
                            if let Err(e) = apply_link_previews_toggle(handle, checked) {
                                log::warn!(
                                    "[MessengerX][LinkPreview] toggle save failed: {e}"
                                );
                                let _ = link_previews_c.set_checked(!checked);
                            }
                        }
                    }

                    // ---- Zoom (radio-like behaviour) ----
                    _ if id.starts_with("zoom_") => {
                        if let Ok(pct) = id[5..].parse::<u32>() {
                            let level = pct as f64 / 100.0;
                            // Enforce radio: uncheck all, check selected.
                            for zitem in &zoom_checks_c {
                                let _ = zitem.set_checked(zitem.id().as_ref() == id);
                            }
                            // Apply native zoom.
                            if let Some(wv) = handle.get_webview_window("main") {
                                let _ = wv.set_zoom(level);
                            }
                            // Persist.
                            let mut s =
                                services::auth::load_settings(handle).unwrap_or_default();
                            s.zoom_level = level;
                            let _ = services::auth::save_settings(handle, &s);
                        }
                    }

                    // ---- Check for updates ----
                    "check_update" => {
                        let h = handle.clone();
                        let tr_none = tr_no_update.clone();
                        let tr_err = tr_update_error.clone();
                        let tr_ready = tr_update_ready.clone();
                        let tr_dlg_title = tr_update_dialog_title.clone();
                        let tr_dlg_body = tr_update_dialog_body.clone();
                        let tr_install = tr_update_install_btn.clone();
                        let tr_later = tr_update_later_btn.clone();
                        tauri::async_runtime::spawn(async move {
                            use tauri_plugin_updater::UpdaterExt;
                            match h.updater() {
                                Ok(updater) => match updater.check().await {
                                    Ok(Some(update)) => {
                                        let ver = update.version.clone();
                                        let body = tr_dlg_body.replace("{}", &ver);
                                        save_check_timestamp(&h);
                                        // Show confirmation dialog before installing.
                                        use tauri_plugin_dialog::{
                                            DialogExt, MessageDialogButtons,
                                        };
                                        let h2 = h.clone();
                                        let tr_ready2 = tr_ready.clone();
                                        let tr_err2 = tr_err.clone();
                                        h.dialog()
                                            .message(&body)
                                            .title(&tr_dlg_title)
                                            .buttons(MessageDialogButtons::OkCancelCustom(
                                                tr_install,
                                                tr_later,
                                            ))
                                            .show(move |confirmed| {
                                                if confirmed {
                                                    tauri::async_runtime::spawn(async move {
                                                        match update
                                                            .download_and_install(
                                                                |_, _| {},
                                                                || {},
                                                            )
                                                            .await
                                                        {
                                                            Ok(()) => {
                                                                let _ = services::notification::show_notification(
                                                                    &h2,
                                                                    "Messenger X",
                                                                    &tr_ready2,
                                                                    "update",
                                                                    false,
                                                                    "updater-installed",
                                                                );
                                                                h2.restart();
                                                            }
                                                            Err(e) => {
                                                                log::warn!(
                                                                    "[MessengerX] Update install failed: {e}"
                                                                );
                                                                let _ = services::notification::show_notification(
                                                                    &h2,
                                                                    "Messenger X",
                                                                    &tr_err2,
                                                                    "update",
                                                                    false,
                                                                    "updater-install-failed",
                                                                );
                                                            }
                                                        }
                                                    });
                                                } else {
                                                    log::info!(
                                                        "[MessengerX] Update v{ver} deferred by user"
                                                    );
                                                }
                                            });
                                    }
                                    Ok(None) => {
                                        save_check_timestamp(&h);
                                        let _ = services::notification::show_notification(
                                            &h, "Messenger X", &tr_none, "update", false,
                                            "updater-up-to-date",
                                        );
                                    }
                                    Err(e) => {
                                        log::warn!(
                                            "[MessengerX] Update check failed: {e}"
                                        );
                                        let _ = services::notification::show_notification(
                                            &h, "Messenger X", &tr_err, "update", false,
                                            "updater-check-failed",
                                        );
                                    }
                                },
                                Err(e) => {
                                    log::warn!("[MessengerX] Updater init failed: {e}");
                                    let _ = services::notification::show_notification(
                                        &h, "Messenger X", &tr_err, "update", false,
                                        "updater-init-failed",
                                    );
                                }
                            }
                        });
                    }

                    // ---- View Logs ----
                    "view_logs" => {
                        if let Ok(log_dir) = handle.path().app_log_dir() {
                            let log_file = log_dir.join("messengerx.log");
                            log::info!(
                                "[MessengerX] view_logs: path={} exists={}",
                                log_file.display(),
                                log_file.exists()
                            );
                            // On Linux (AppImage): use open_log_on_linux() which
                            // strips LD_LIBRARY_PATH/LD_PRELOAD before spawning.
                            // Step 1: xdg-open on a .txt symlink (text editor).
                            // Step 2: terminal + less fallback.
                            // Step 3: xdg-open on log directory (file manager).
                            #[cfg(target_os = "linux")]
                            open_log_on_linux(&log_dir, &log_file);

                            #[cfg(not(target_os = "linux"))]
                            {
                                use tauri_plugin_opener::OpenerExt;
                                let p = if log_file.exists() {
                                    log_file.to_string_lossy().into_owned()
                                } else {
                                    let _ = std::fs::create_dir_all(&log_dir);
                                    log_dir.to_string_lossy().into_owned()
                                };
                                if let Err(e) =
                                    handle.opener().open_path(p, None::<&str>)
                                {
                                    log::warn!(
                                        "[MessengerX] view_logs: opener failed: {e}"
                                    );
                                }
                            }
                        }
                    }

                    // ---- Clear Logs ----
                    "clear_logs" => {
                        if let Ok(log_dir) = handle.path().app_log_dir() {
                            for name in &["messengerx.log", "messengerx.log.old"] {
                                let path = log_dir.join(name);
                                if path.exists() {
                                    if let Err(e) = std::fs::remove_file(&path) {
                                        log::warn!("[MessengerX] Failed to delete {}: {e}", path.display());
                                    } else {
                                        log::info!("[MessengerX] Deleted log file: {}", path.display());
                                    }
                                }
                            }
                        }
                    }

                    // ---- Log out & clear data ----
                    "logout" => {
                        if let Err(e) = services::cache::clear_snapshots(handle) {
                            log::warn!("[MessengerX] Failed to clear snapshots during logout: {e}");
                        }
                        if let Err(e) = services::cache::clear_dom_snapshots(handle) {
                            log::warn!(
                                "[MessengerX] Failed to clear legacy DOM snapshots during logout: {e}"
                            );
                        }
                        let defaults = crate::commands::AppSettings::default();
                        let _ = services::auth::save_settings(handle, &defaults);

                        // Reset all checkbox states to defaults.
                        let _ = stay_logged_in_c.set_checked(defaults.stay_logged_in);
                        let _ = notifications_c.set_checked(defaults.notifications_enabled);
                        let _ = notification_sound_c.set_checked(defaults.notification_sound);
                        let _ = start_minimized_c.set_checked(defaults.start_minimized);
                        let _ = auto_update_c.set_checked(defaults.auto_update);
                        let _ = link_previews_c.set_checked(defaults.link_previews_enabled);

                        // Reset zoom to 100 %.
                        for zitem in &zoom_checks_c {
                            let _ =
                                zitem.set_checked(zitem.id().as_ref() == "zoom_100");
                        }
                        if let Some(wv) = handle.get_webview_window("main") {
                            let _ = wv.set_zoom(1.0);
                        }

                        // Reset appearance to system.
                        let _ = appearance_system_c.set_checked(true);
                        let _ = appearance_dark_c.set_checked(false);
                        let _ = appearance_light_c.set_checked(false);
                        if let Some(wv) = handle.get_webview_window("main") {
                            let _ = wv.set_theme(None);
                        }

                        // Disable autostart.
                        {
                            use tauri_plugin_autostart::ManagerExt;
                            let _ = handle.autolaunch().disable();
                        }
                        let _ = autostart_c.set_checked(false);

                        // Best-effort client-side clear of JS-accessible cookies
                        // (including path variants), localStorage, and sessionStorage
                        // before navigating to messenger.com.  HttpOnly cookies and
                        // cookies for other origins are not affected by this script.
                        if let Some(wv) = handle.get_webview_window("main") {
                            if let Err(e) = wv.eval(LOGOUT_CLEAR_SCRIPT) {
                                log::warn!("[MessengerX] Failed to eval logout clear script: {e}");
                            }
                            let _ = wv.show();
                            let _ = wv.set_focus();
                        }
                    }

                    // ---- Quit ----
                    "tray_quit" => {
                        handle.exit(0);
                    }

                    _ => {}
                }
            })
            .build(app)
        {
            Ok(_tray) => {}
            Err(e) => log::warn!("[MessengerX] Failed to create tray icon: {e}"),
        }
    }

    // ------------------------------------------------------------------
    // 6b. macOS application menu bar — full settings menu.
    //     All items that would be in the tray on Windows / Linux are
    //     placed here instead.  No tray icon is used on macOS.
    // ------------------------------------------------------------------
    #[cfg(target_os = "macos")]
    {
        use tauri::menu::CheckMenuItemBuilder;

        // Load current autostart state from the OS (may differ from saved).
        let autostart_checked = {
            use tauri_plugin_autostart::ManagerExt;
            app.autolaunch().is_enabled().unwrap_or(settings.autostart)
        };

        // --- Build all menu items ---

        let show_item = MenuItemBuilder::with_id("tray_show", &tr.tray_show).build(app)?;

        let stay_logged_in_item =
            CheckMenuItemBuilder::with_id("stay_logged_in", &tr.settings_stay_logged_in)
                .checked(settings.stay_logged_in)
                .build(app)?;

        let notifications_item = CheckMenuItemBuilder::with_id(
            "notifications_enabled",
            &tr.settings_notifications_enabled,
        )
        .checked(settings.notifications_enabled)
        .build(app)?;

        let notification_sound_item =
            CheckMenuItemBuilder::with_id("notification_sound", &tr.settings_notification_sound)
                .checked(settings.notification_sound)
                .build(app)?;

        // Appearance submenu with radio-like CheckMenuItems (System/Dark/Light)
        let appearance_system_item =
            CheckMenuItemBuilder::with_id("appearance_system", &tr.settings_appearance_system)
                .checked(settings.appearance == "system")
                .build(app)?;

        let appearance_dark_item =
            CheckMenuItemBuilder::with_id("appearance_dark", &tr.settings_appearance_dark)
                .checked(settings.appearance == "dark")
                .build(app)?;

        let appearance_light_item =
            CheckMenuItemBuilder::with_id("appearance_light", &tr.settings_appearance_light)
                .checked(settings.appearance == "light")
                .build(app)?;

        let appearance_submenu = SubmenuBuilder::new(app, &tr.settings_appearance)
            .item(&appearance_system_item)
            .item(&appearance_dark_item)
            .item(&appearance_light_item)
            .build()?;

        // Zoom submenu with radio-like CheckMenuItems (60%–120%)
        let zoom_levels: &[(u32, &str)] = &[
            (60, "60%"),
            (70, "70%"),
            (80, "80%"),
            (90, "90%"),
            (100, "100%"),
            (110, "110%"),
            (120, "120%"),
        ];
        let current_zoom_pct = (settings.zoom_level * 100.0).round() as u32;
        let mut zoom_checks: Vec<tauri::menu::CheckMenuItem<tauri::Wry>> = Vec::new();
        for &(pct, label) in zoom_levels {
            let item = CheckMenuItemBuilder::with_id(format!("zoom_{pct}"), label)
                .checked(pct == current_zoom_pct)
                .build(app)?;
            zoom_checks.push(item);
        }

        let mut zoom_builder = SubmenuBuilder::new(app, &tr.settings_zoom_level);
        for item in &zoom_checks {
            zoom_builder = zoom_builder.item(item);
        }
        let zoom_submenu = zoom_builder.build()?;

        let autostart_item = CheckMenuItemBuilder::with_id("autostart", &tr.settings_autostart)
            .checked(autostart_checked)
            .build(app)?;

        let start_minimized_item =
            CheckMenuItemBuilder::with_id("start_minimized", &tr.settings_start_minimized)
                .checked(settings.start_minimized)
                .build(app)?;

        let auto_update_item =
            CheckMenuItemBuilder::with_id("auto_update", &tr.settings_auto_update)
                .checked(settings.auto_update)
                .build(app)?;

        let link_previews_item =
            CheckMenuItemBuilder::with_id("link_previews_enabled", &tr.settings_link_previews)
                .checked(settings.link_previews_enabled)
                .build(app)?;

        let check_update_item =
            MenuItemBuilder::with_id("check_update", &tr.settings_check_update).build(app)?;

        let view_logs_item =
            MenuItemBuilder::with_id("view_logs", &tr.settings_view_logs).build(app)?;

        let clear_logs_item =
            MenuItemBuilder::with_id("clear_logs", &tr.settings_clear_logs).build(app)?;

        let logout_item = MenuItemBuilder::with_id("logout", &tr.settings_logout).build(app)?;

        // Debug menu item — opens WebView DevTools (F12).
        #[cfg(debug_assertions)]
        let inspect_item = MenuItemBuilder::with_id("inspect", "Inspect")
            .accelerator("F12")
            .build(app)?;

        // Non-interactive version label shown at the top of the app submenu.
        let version_str = format!("v{}", app.package_info().version);
        let version_item = MenuItemBuilder::with_id("app_version_macos", &version_str)
            .enabled(false)
            .build(app)?;

        // --- Separators ---
        let sep1 = PredefinedMenuItem::separator(app)?;
        let sep2 = PredefinedMenuItem::separator(app)?;
        let sep3 = PredefinedMenuItem::separator(app)?;
        let sep4 = PredefinedMenuItem::separator(app)?;
        let sep5 = PredefinedMenuItem::separator(app)?;
        let sep6 = PredefinedMenuItem::separator(app)?;

        // --- Assemble app submenu ---
        #[allow(unused_mut)]
        let mut app_submenu_builder = SubmenuBuilder::new(app, "Messenger X")
            .item(&version_item)
            .item(&sep1)
            .item(&show_item)
            .item(&sep2)
            .item(&stay_logged_in_item)
            .item(&sep3)
            .item(&notifications_item)
            .item(&notification_sound_item)
            .item(&sep4)
            .item(&appearance_submenu)
            .item(&zoom_submenu)
            .item(&sep5)
            .item(&autostart_item)
            .item(&start_minimized_item)
            .item(&auto_update_item)
            .item(&link_previews_item)
            .item(&check_update_item)
            .item(&sep6)
            .item(&view_logs_item)
            .item(&clear_logs_item)
            .item(&logout_item);

        #[cfg(debug_assertions)]
        {
            app_submenu_builder = app_submenu_builder.separator().item(&inspect_item);
        }

        let app_submenu = app_submenu_builder.separator().quit().build()?;

        let edit_submenu = SubmenuBuilder::new(app, "Edit")
            .undo()
            .redo()
            .separator()
            .cut()
            .copy()
            .paste()
            .select_all()
            .build()?;

        let app_menu = MenuBuilder::new(app)
            .items(&[&app_submenu, &edit_submenu])
            .build()?;

        app.set_menu(app_menu)?;

        // --- Clone items for the menu-event closure ---
        let h = app.handle().clone();
        let stay_logged_in_c = stay_logged_in_item.clone();
        let notifications_c = notifications_item.clone();
        let notification_sound_c = notification_sound_item.clone();
        let autostart_c = autostart_item.clone();
        let start_minimized_c = start_minimized_item.clone();
        let auto_update_c = auto_update_item.clone();
        let link_previews_c = link_previews_item.clone();
        let zoom_checks_c = zoom_checks.clone();
        let appearance_system_c = appearance_system_item.clone();
        let appearance_dark_c = appearance_dark_item.clone();
        let appearance_light_c = appearance_light_item.clone();

        // Translated strings for update-check notifications and dialog.
        let tr_no_update = tr.settings_no_update.clone();
        let tr_update_error = tr.settings_update_error.clone();
        // Translated strings for the update confirmation dialog.
        let tr_update_dialog_title = tr.settings_update_dialog_title.clone();
        let tr_update_dialog_body = tr.settings_update_dialog_body.clone();
        let tr_update_install_btn = tr.settings_update_install_btn.clone();
        let tr_update_later_btn = tr.settings_update_later_btn.clone();

        app.on_menu_event(move |_app, event| {
            let id = event.id().as_ref();

            match id {
                // ---- Show window ----
                "tray_show" => {
                    if let Some(window) = h.get_webview_window("main") {
                        let _ = window.show();
                        let _ = window.unminimize();
                        let _ = window.set_focus();
                    }
                }

                // ---- Toggle: stay logged in ----
                "stay_logged_in" => {
                    if let Ok(checked) = stay_logged_in_c.is_checked() {
                        let mut s = services::auth::load_settings(&h).unwrap_or_default();
                        s.stay_logged_in = checked;
                        let _ = services::auth::save_settings(&h, &s);
                    }
                }

                // ---- Toggle: notifications enabled ----
                "notifications_enabled" => {
                    if let Ok(checked) = notifications_c.is_checked() {
                        let mut s = services::auth::load_settings(&h).unwrap_or_default();
                        s.notifications_enabled = checked;
                        let _ = services::auth::save_settings(&h, &s);
                    }
                }

                // ---- Toggle: notification sound ----
                "notification_sound" => {
                    if let Ok(checked) = notification_sound_c.is_checked() {
                        let mut s = services::auth::load_settings(&h).unwrap_or_default();
                        s.notification_sound = checked;
                        let _ = services::auth::save_settings(&h, &s);
                    }
                }

                // ---- Appearance (radio-like behaviour) ----
                _ if id.starts_with("appearance_") => {
                    let mode = &id["appearance_".len()..]; // "system", "dark", or "light"
                                                           // Enforce radio: uncheck all, check selected.
                    let _ = appearance_system_c.set_checked(mode == "system");
                    let _ = appearance_dark_c.set_checked(mode == "dark");
                    let _ = appearance_light_c.set_checked(mode == "light");
                    // Persist.
                    let mut s = services::auth::load_settings(&h).unwrap_or_default();
                    s.appearance = mode.to_string();
                    let _ = services::auth::save_settings(&h, &s);
                    // Apply: store in sessionStorage + reload so the
                    // initialization_script picks up the new value.
                    if let Some(wv) = h.get_webview_window("main") {
                        let script = format!(
                            "sessionStorage.setItem('__mx_appearance','{}');\
                             window.location.reload();",
                            mode
                        );
                        if let Err(e) = wv.eval(&script) {
                            log::warn!("[MessengerX][Appearance] eval failed: {e}");
                        }
                        // Update window chrome theme (title bar) immediately.
                        let theme = match mode {
                            "dark" => Some(tauri::Theme::Dark),
                            "light" => Some(tauri::Theme::Light),
                            _ => None,
                        };
                        let _ = wv.set_theme(theme);
                    }
                }

                // ---- Toggle: autostart ----
                "autostart" => {
                    if let Ok(checked) = autostart_c.is_checked() {
                        use tauri_plugin_autostart::ManagerExt;
                        let autolaunch = h.autolaunch();
                        if checked {
                            let _ = autolaunch.enable();
                        } else {
                            let _ = autolaunch.disable();
                        }
                        let mut s = services::auth::load_settings(&h).unwrap_or_default();
                        s.autostart = checked;
                        let _ = services::auth::save_settings(&h, &s);
                    }
                }

                // ---- Toggle: start minimized ----
                "start_minimized" => {
                    if let Ok(checked) = start_minimized_c.is_checked() {
                        let mut s = services::auth::load_settings(&h).unwrap_or_default();
                        s.start_minimized = checked;
                        let _ = services::auth::save_settings(&h, &s);
                    }
                }

                // ---- Toggle: auto-update ----
                "auto_update" => {
                    if let Ok(checked) = auto_update_c.is_checked() {
                        let mut s = services::auth::load_settings(&h).unwrap_or_default();
                        s.auto_update = checked;
                        let _ = services::auth::save_settings(&h, &s);
                    }
                }

                // ---- Toggle: automatic link previews ----
                "link_previews_enabled" => {
                    if let Ok(checked) = link_previews_c.is_checked() {
                        if let Err(e) = apply_link_previews_toggle(&h, checked) {
                            log::warn!("[MessengerX][LinkPreview] toggle save failed: {e}");
                            let _ = link_previews_c.set_checked(!checked);
                        }
                    }
                }

                // ---- Zoom (radio-like behaviour) ----
                _ if id.starts_with("zoom_") => {
                    if let Ok(pct) = id[5..].parse::<u32>() {
                        let level = pct as f64 / 100.0;
                        // Enforce radio: uncheck all, check selected.
                        for zitem in &zoom_checks_c {
                            let _ = zitem.set_checked(zitem.id().as_ref() == id);
                        }
                        // Apply native zoom.
                        if let Some(wv) = h.get_webview_window("main") {
                            let _ = wv.set_zoom(level);
                        }
                        // Persist.
                        let mut s = services::auth::load_settings(&h).unwrap_or_default();
                        s.zoom_level = level;
                        let _ = services::auth::save_settings(&h, &s);
                    }
                }

                // ---- Check for updates ----
                "check_update" => {
                    let h2 = h.clone();
                    let tr_none = tr_no_update.clone();
                    let tr_err = tr_update_error.clone();
                    let tr_dlg_title = tr_update_dialog_title.clone();
                    let tr_dlg_body = tr_update_dialog_body.clone();
                    let tr_install = tr_update_install_btn.clone();
                    let tr_later = tr_update_later_btn.clone();
                    tauri::async_runtime::spawn(async move {
                        use tauri_plugin_updater::UpdaterExt;
                        match h2.updater() {
                            Ok(updater) => match updater.check().await {
                                Ok(Some(update)) => {
                                    let ver = update.version.clone();
                                    let body = tr_dlg_body.replace("{}", &ver);
                                    save_check_timestamp(&h2);
                                    // Show confirmation dialog.
                                    // On macOS, auto-install is blocked by Gatekeeper until
                                    // notarization is implemented (FEAT-003); the dialog
                                    // informs the user and the install branch is a no-op.
                                    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
                                    h2.dialog()
                                        .message(&body)
                                        .title(&tr_dlg_title)
                                        .buttons(MessageDialogButtons::OkCancelCustom(
                                            tr_install, tr_later,
                                        ))
                                        .show(move |confirmed| {
                                            if confirmed {
                                                // Gatekeeper blocks install without notarization.
                                                log::info!(
                                                    "[MessengerX] Update v{ver} \
                                                     acknowledged (macOS — install \
                                                     requires notarization, FEAT-003)"
                                                );
                                            } else {
                                                log::info!(
                                                    "[MessengerX] Update v{ver} deferred by user"
                                                );
                                            }
                                        });
                                }
                                Ok(None) => {
                                    save_check_timestamp(&h2);
                                    let _ = services::notification::show_notification(
                                        &h2,
                                        "Messenger X",
                                        &tr_none,
                                        "update",
                                        false,
                                        "updater-up-to-date",
                                    );
                                }
                                Err(e) => {
                                    log::warn!("[MessengerX] Update check failed: {e}");
                                    let _ = services::notification::show_notification(
                                        &h2,
                                        "Messenger X",
                                        &tr_err,
                                        "update",
                                        false,
                                        "updater-check-failed",
                                    );
                                }
                            },
                            Err(e) => {
                                log::warn!("[MessengerX] Updater init failed: {e}");
                                let _ = services::notification::show_notification(
                                    &h2,
                                    "Messenger X",
                                    &tr_err,
                                    "update",
                                    false,
                                    "updater-init-failed",
                                );
                            }
                        }
                    });
                }

                // ---- View Logs ----
                "view_logs" => {
                    use tauri_plugin_opener::OpenerExt;
                    if let Ok(log_dir) = h.path().app_log_dir() {
                        let log_file = log_dir.join("messengerx.log");
                        log::info!(
                            "[MessengerX] view_logs: path={} exists={}",
                            log_file.display(),
                            log_file.exists()
                        );
                        let p = if log_file.exists() {
                            log_file.to_string_lossy().into_owned()
                        } else {
                            let _ = std::fs::create_dir_all(&log_dir);
                            log_dir.to_string_lossy().into_owned()
                        };
                        if let Err(e) = h.opener().open_path(p, None::<&str>) {
                            log::warn!("[MessengerX] view_logs: opener failed: {e}");
                        }
                    }
                }

                // ---- Clear Logs ----
                "clear_logs" => {
                    if let Ok(log_dir) = h.path().app_log_dir() {
                        for name in &["messengerx.log", "messengerx.log.old"] {
                            let path = log_dir.join(name);
                            if path.exists() {
                                if let Err(e) = std::fs::remove_file(&path) {
                                    log::warn!(
                                        "[MessengerX] Failed to delete {}: {e}",
                                        path.display()
                                    );
                                } else {
                                    log::info!("[MessengerX] Deleted log file: {}", path.display());
                                }
                            }
                        }
                    }
                }

                // ---- Log out & clear data ----
                "logout" => {
                    if let Err(e) = services::cache::clear_snapshots(&h) {
                        log::warn!("[MessengerX] Failed to clear snapshots during logout: {e}");
                    }
                    if let Err(e) = services::cache::clear_dom_snapshots(&h) {
                        log::warn!(
                            "[MessengerX] Failed to clear legacy DOM snapshots during logout: {e}"
                        );
                    }
                    let defaults = commands::AppSettings::default();
                    let _ = services::auth::save_settings(&h, &defaults);

                    // Reset all checkbox states to defaults.
                    let _ = stay_logged_in_c.set_checked(defaults.stay_logged_in);
                    let _ = notifications_c.set_checked(defaults.notifications_enabled);
                    let _ = notification_sound_c.set_checked(defaults.notification_sound);
                    let _ = start_minimized_c.set_checked(defaults.start_minimized);
                    let _ = auto_update_c.set_checked(defaults.auto_update);
                    let _ = link_previews_c.set_checked(defaults.link_previews_enabled);

                    // Reset zoom to 100 %.
                    for zitem in &zoom_checks_c {
                        let _ = zitem.set_checked(zitem.id().as_ref() == "zoom_100");
                    }
                    if let Some(wv) = h.get_webview_window("main") {
                        let _ = wv.set_zoom(1.0);
                    }

                    // Reset appearance to system.
                    let _ = appearance_system_c.set_checked(true);
                    let _ = appearance_dark_c.set_checked(false);
                    let _ = appearance_light_c.set_checked(false);
                    if let Some(wv) = h.get_webview_window("main") {
                        let _ = wv.set_theme(None);
                    }

                    // Disable autostart.
                    {
                        use tauri_plugin_autostart::ManagerExt;
                        let _ = h.autolaunch().disable();
                    }
                    let _ = autostart_c.set_checked(false);

                    // Best-effort client-side clear of JS-accessible cookies
                    // (including path variants), localStorage, and sessionStorage
                    // before navigating to messenger.com.  HttpOnly cookies and
                    // cookies for other origins are not affected by this script.
                    if let Some(wv) = h.get_webview_window("main") {
                        if let Err(e) = wv.eval(LOGOUT_CLEAR_SCRIPT) {
                            log::warn!("[MessengerX] Failed to eval logout clear script: {e}");
                        }
                        let _ = wv.show();
                        let _ = wv.set_focus();
                    }
                }

                // ---- Open DevTools (debug builds only) ----
                #[cfg(debug_assertions)]
                "inspect" => {
                    if let Some(wv) = h.get_webview_window("main") {
                        wv.open_devtools();
                    }
                }

                _ => {}
            }
        });
    }

    // ------------------------------------------------------------------
    // 7. Periodic snapshot timer (every 60 seconds).
    //    The JS itself guards against offline/error pages (see
    //    `SNAPSHOT_TRIGGER_SCRIPT`).
    // ------------------------------------------------------------------
    let snapshot_webview = webview.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
        if let Err(e) = snapshot_webview.eval(SNAPSHOT_TRIGGER_SCRIPT) {
            log::warn!("[MessengerX] Failed to trigger snapshot: {e}");
        }
    });

    // ------------------------------------------------------------------
    // 8. Startup auto-update check (once every ≥ 30 days).
    //    Only runs if `auto_update` is enabled in user settings.
    //    A 5-second startup delay ensures the main window is fully
    //    initialised before the dialog may appear.
    // ------------------------------------------------------------------
    if settings.auto_update {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let should_check = match settings.last_update_check_secs {
            None => true,
            Some(last) => now_secs.saturating_sub(last) >= 30 * 24 * 3600,
        };
        if should_check {
            let startup_handle = app.handle().clone();
            let tr_dlg_title_su = tr.settings_update_dialog_title.clone();
            let tr_dlg_body_su = tr.settings_update_dialog_body.clone();
            let tr_install_su = tr.settings_update_install_btn.clone();
            let tr_later_su = tr.settings_update_later_btn.clone();
            // Install-path strings — only needed on non-macOS where
            // `download_and_install` is actually called.
            #[cfg(not(target_os = "macos"))]
            let tr_ready_su = tr.settings_update_ready.clone();
            #[cfg(not(target_os = "macos"))]
            let tr_err_su = tr.settings_update_error.clone();
            std::thread::spawn(move || {
                // Give the app time to finish initialising.
                std::thread::sleep(std::time::Duration::from_secs(5));
                tauri::async_runtime::spawn(async move {
                    use tauri_plugin_updater::UpdaterExt;
                    match startup_handle.updater() {
                        Ok(updater) => match updater.check().await {
                            Ok(Some(update)) => {
                                let ver = update.version.clone();
                                let body = tr_dlg_body_su.replace("{}", &ver);
                                save_check_timestamp(&startup_handle);
                                use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
                                // Windows / Linux: show dialog and install if confirmed.
                                #[cfg(not(target_os = "macos"))]
                                {
                                    let h_install = startup_handle.clone();
                                    let tr_ready_c = tr_ready_su;
                                    let tr_err_c = tr_err_su;
                                    startup_handle
                                        .dialog()
                                        .message(&body)
                                        .title(&tr_dlg_title_su)
                                        .buttons(MessageDialogButtons::OkCancelCustom(
                                            tr_install_su,
                                            tr_later_su,
                                        ))
                                        .show(move |confirmed| {
                                            if confirmed {
                                                tauri::async_runtime::spawn(async move {
                                                    match update
                                                        .download_and_install(|_, _| {}, || {})
                                                        .await
                                                    {
                                                        Ok(()) => {
                                                            let _ = services::notification::show_notification(
                                                                &h_install,
                                                                "Messenger X",
                                                                &tr_ready_c,
                                                                "update",
                                                                false,
                                                                "updater-startup-installed",
                                                            );
                                                            h_install.restart();
                                                        }
                                                        Err(e) => {
                                                            log::warn!(
                                                                "[MessengerX] Startup update install failed: {e}"
                                                            );
                                                            let _ = services::notification::show_notification(
                                                                &h_install,
                                                                "Messenger X",
                                                                &tr_err_c,
                                                                "update",
                                                                false,
                                                                "updater-startup-install-failed",
                                                            );
                                                        }
                                                    }
                                                });
                                            } else {
                                                log::info!(
                                                    "[MessengerX] Startup update v{ver} \
                                                     deferred by user"
                                                );
                                            }
                                        });
                                }
                                // macOS: show informational dialog only — auto-install
                                // is blocked by Gatekeeper until notarization (FEAT-003).
                                #[cfg(target_os = "macos")]
                                startup_handle
                                    .dialog()
                                    .message(&body)
                                    .title(&tr_dlg_title_su)
                                    .buttons(MessageDialogButtons::OkCancelCustom(
                                        tr_install_su,
                                        tr_later_su,
                                    ))
                                    .show(move |confirmed| {
                                        if confirmed {
                                            log::info!(
                                                "[MessengerX] Startup update v{ver} \
                                                 acknowledged (macOS — install requires \
                                                 notarization, FEAT-003)"
                                            );
                                        } else {
                                            log::info!(
                                                "[MessengerX] Startup update v{ver} \
                                                 deferred by user"
                                            );
                                        }
                                    });
                            }
                            Ok(None) => {
                                save_check_timestamp(&startup_handle);
                                log::debug!("[MessengerX] Startup check: no update available");
                            }
                            Err(e) => {
                                log::warn!("[MessengerX] Startup update check failed: {e}");
                            }
                        },
                        Err(e) => {
                            log::warn!("[MessengerX] Startup updater init failed: {e}");
                        }
                    }
                });
            });
        }
    }

    let link_preview_script_label = if settings.link_previews_enabled {
        "linkPreview"
    } else {
        "linkPreview(disabled)"
    };
    let scripts_summary = format!(
        "notif,unread,diag,audio,mediaErr,mediaLoad,dragDrop,gifDebug,consoleErr,network,websocket,perf,offline,zoom,scroll,appearance,call,callUnlock,windowOpen,{}",
        link_preview_script_label
    );
    log::info!(
        "[MessengerX][Boot] setup_app complete (t={}ms) scripts=\"{}\" zoom={} appearance={:?} online={}",
        setup_started.elapsed().as_millis(),
        scripts_summary,
        zoom_level,
        settings.appearance,
        is_online
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    fn production_source() -> &'static str {
        const SOURCE: &str = include_str!("lib.rs");
        let marker = "\n#[cfg(test)]\nmod tests";
        match SOURCE.find(marker) {
            Some(index) => &SOURCE[..index],
            None => SOURCE,
        }
    }

    mod diagnostic_telemetry {
        use super::super::{DIAGNOSTIC_TELEMETRY_SCRIPT, NETWORK_LOGGER_SCRIPT};

        #[test]
        fn network_xhr_loadend_correlates_by_frozen_snapshot() {
            let override_start = NETWORK_LOGGER_SCRIPT
                .find("XMLHttpRequest.prototype.send = function()")
                .expect("network XHR send override missing");
            let override_end = NETWORK_LOGGER_SCRIPT[override_start..]
                .find("nlog('Network logger registered")
                .map(|offset| override_start + offset)
                .expect("network footer must follow the send override");
            let proxy = &NETWORK_LOGGER_SCRIPT[override_start..override_end];
            assert!(
                proxy.contains("self.removeEventListener('loadend', self._netLogLoadendHandler)"),
                "network XHR send override must replace its per-send handler (exactly one listener) instead of accumulating"
            );
            assert_eq!(
                proxy.matches("addEventListener('loadend'").count(),
                1,
                "network XHR send override must attach the fresh per-send handler in exactly one place"
            );
            assert!(
                proxy.contains("nlog('xhr end id=' + reqId"),
                "network XHR loadend must log from the frozen per-send snapshot (reqId), never from mutable instance fields"
            );
            assert!(
                !proxy.contains("_netLogLoadendOpenId"),
                "the snapshot-compare guard is insufficient when loadend from an in-flight request is superseded by a later send — the per-send replace pattern must be used instead"
            );
        }

        #[test]
        fn dlog_consumes_async_invoke_rejections() {
            let dlog_start = DIAGNOSTIC_TELEMETRY_SCRIPT
                .find("function dlog(msg)")
                .expect("dlog helper missing");
            let dlog_end = DIAGNOSTIC_TELEMETRY_SCRIPT[dlog_start..]
                .find("var _ipcAvailable")
                .map(|offset| dlog_start + offset)
                .expect("IPC probe must follow dlog helper");
            let dlog = &DIAGNOSTIC_TELEMETRY_SCRIPT[dlog_start..dlog_end];

            assert!(
                dlog.contains(".catch(function() {})"),
                "dlog must consume rejected js_log invokes to prevent an unhandledrejection loop"
            );
        }

        #[test]
        fn diagnostic_xhr_loadend_listener_is_installed_once() {
            let proxy_start = DIAGNOSTIC_TELEMETRY_SCRIPT
                .find("XHRProto.open = function(method, url)")
                .expect("diagnostic XHR open override missing");
            let proxy_end = DIAGNOSTIC_TELEMETRY_SCRIPT[proxy_start..]
                .find("dlog('[HTTP] proxies installed')")
                .map(|offset| proxy_start + offset)
                .expect("HTTP proxies footer must follow the XHR override");
            let proxy = &DIAGNOSTIC_TELEMETRY_SCRIPT[proxy_start..proxy_end];
            assert!(
                proxy.contains("this.__mxDiagMatched = matched"),
                "diagnostic XHR override must update the per-open match state on every open so reused XHR objects cannot log stale URLs"
            );
            assert!(
                proxy.contains("if (self.__mxDiagOpenId !== diagOpenId) return;"),
                "diagnostic XHR loadend callback must attribute events to the open() call that installed them (frozen snapshot) so superseded requests are ignored"
            );
            assert!(
                proxy.contains("this.removeEventListener('loadend', this.__mxDiagLoadendHandler)"),
                "diagnostic XHR override must replace its per-open handler (exactly one listener) instead of accumulating"
            );
            assert_eq!(
                proxy.matches("this.removeEventListener('loadend'").count(),
                1,
                "diagnostic XHR override must detach the previous handler in exactly one place"
            );
            assert_eq!(
                proxy.matches("addEventListener('loadend'").count(),
                1,
                "diagnostic XHR override must attach the fresh per-open handler in exactly one place"
            );
        }
    }

    mod telemetry_performance_audit {
        use super::super::{
            AUDIO_HOOK_SCRIPT, CALL_BUTTON_UNLOCK_SCRIPT, CALL_COMPAT_SCRIPT,
            CONSOLE_ERROR_LOGGER_SCRIPT, DIAGNOSTIC_TELEMETRY_SCRIPT, DRAG_DROP_LOGGER_SCRIPT,
            GIF_DEBUG_SCRIPT, LINK_PREVIEW_SCRIPT, MEDIA_ERROR_LOGGER_SCRIPT,
            MEDIA_LOAD_LOGGER_SCRIPT, NETWORK_LOGGER_SCRIPT, NOTIFICATION_OVERRIDE_SCRIPT,
            PERFORMANCE_LOGGER_SCRIPT, UNREAD_OBSERVER_SCRIPT, WEBSOCKET_LOGGER_SCRIPT,
            WINDOW_OPEN_OVERRIDE_SCRIPT,
        };

        // Linux-only script; gated import to keep macOS/Windows test builds warning-free.
        #[cfg(target_os = "linux")]
        use super::super::VISIBILITY_OVERRIDE_SCRIPT;

        fn assert_js_log_rejections_consumed(name: &str, script: &str) {
            let needle = "core.invoke('js_log'";
            let matches: Vec<usize> = script
                .match_indices(needle)
                .map(|(offset, _)| offset)
                .collect();
            assert!(
                !matches.is_empty(),
                "{name} contains no js_log invokes — audit needle stale?"
            );
            for offset in matches {
                let statement_end = script[offset..]
                    .find(';')
                    .map(|end| offset + end + 1)
                    .expect("js_log statement must end with a semicolon");
                let statement = &script[offset..statement_end];
                assert!(
                    statement.contains(".catch(function() {})"),
                    "{name} has a fire-and-forget js_log invoke without rejection handling: {statement}"
                );
            }
        }

        #[test]
        fn all_js_log_invocations_consume_rejections() {
            let scripts = [
                ("notification", NOTIFICATION_OVERRIDE_SCRIPT),
                ("unread", UNREAD_OBSERVER_SCRIPT),
                ("call-compat", CALL_COMPAT_SCRIPT),
                ("call-unlock", CALL_BUTTON_UNLOCK_SCRIPT),
                ("window-open", WINDOW_OPEN_OVERRIDE_SCRIPT),
                ("link-preview", LINK_PREVIEW_SCRIPT),
                ("diagnostic", DIAGNOSTIC_TELEMETRY_SCRIPT),
                ("audio", AUDIO_HOOK_SCRIPT),
                ("media-error", MEDIA_ERROR_LOGGER_SCRIPT),
                ("media-load", MEDIA_LOAD_LOGGER_SCRIPT),
                ("drag-drop", DRAG_DROP_LOGGER_SCRIPT),
                ("gif", GIF_DEBUG_SCRIPT),
                ("console", CONSOLE_ERROR_LOGGER_SCRIPT),
                ("network", NETWORK_LOGGER_SCRIPT),
                ("websocket", WEBSOCKET_LOGGER_SCRIPT),
                ("performance", PERFORMANCE_LOGGER_SCRIPT),
                #[cfg(target_os = "linux")]
                ("visibility", VISIBILITY_OVERRIDE_SCRIPT),
            ];
            for (name, script) in scripts {
                assert_js_log_rejections_consumed(name, script);
            }
        }

        // Linux-only script; audit the shared visibility override in place so
        // the rejection-handling invariant is verified on every platform's test run.
        #[cfg(not(target_os = "linux"))]
        #[test]
        fn visibility_script_js_log_invocations_consume_rejections() {
            const SOURCE: &str = include_str!("lib.rs");
            let start = SOURCE
                .find("const VISIBILITY_OVERRIDE_SCRIPT: &str")
                .expect("visibility override script must exist in lib.rs");
            let end = SOURCE[start..]
                .find("\nconst ")
                .map(|offset| start + offset)
                .unwrap_or(SOURCE.len());
            assert_js_log_rejections_consumed("visibility", &SOURCE[start..end]);
        }

        #[test]
        fn recurring_telemetry_uses_conservative_intervals() {
            assert!(GIF_DEBUG_SCRIPT.contains("setInterval(checkGifState, 5000)"));
            assert!(
                PERFORMANCE_LOGGER_SCRIPT.contains("setInterval(logPerformanceSnapshot, 30000)")
            );
            assert!(PERFORMANCE_LOGGER_SCRIPT.contains("}, 10000)"));
            assert!(!GIF_DEBUG_SCRIPT.contains("setInterval(checkGifState, 1000)"));
            assert!(!PERFORMANCE_LOGGER_SCRIPT.contains("}, 1000)"));
        }

        #[test]
        fn whole_document_scan_is_limited_to_performance_snapshot() {
            let telemetry_scripts = [
                MEDIA_LOAD_LOGGER_SCRIPT,
                DRAG_DROP_LOGGER_SCRIPT,
                GIF_DEBUG_SCRIPT,
                CONSOLE_ERROR_LOGGER_SCRIPT,
                NETWORK_LOGGER_SCRIPT,
                WEBSOCKET_LOGGER_SCRIPT,
                PERFORMANCE_LOGGER_SCRIPT,
            ];
            let whole_document_scans = telemetry_scripts
                .iter()
                .map(|script| script.matches("document.querySelectorAll('*')").count())
                .sum::<usize>();
            assert_eq!(whole_document_scans, 1);
        }

        #[test]
        fn media_observer_is_created_once_outside_its_callback() {
            assert_eq!(
                MEDIA_LOAD_LOGGER_SCRIPT
                    .matches("new MutationObserver")
                    .count(),
                1
            );
        }
    }

    mod facebook_navigation {
        use super::super::is_facebook_in_app_path;

        #[test]
        fn keeps_two_step_authentication_in_app() {
            assert!(is_facebook_in_app_path(
                "/two_step_verification/authentication/"
            ));
            assert!(is_facebook_in_app_path("/two_step_verification"));
        }

        #[test]
        fn keeps_existing_login_and_call_paths_in_app() {
            assert!(is_facebook_in_app_path("/login/password/"));
            assert!(is_facebook_in_app_path("/oauth/authorize/"));
            assert!(is_facebook_in_app_path("/groupcall/ROOM"));
        }

        #[test]
        fn rejects_profile_paths() {
            assert!(!is_facebook_in_app_path("/some.user"));
            assert!(!is_facebook_in_app_path("/profile.php"));
        }
    }

    mod link_shim_resolution {
        use super::super::resolve_facebook_shim_url;

        fn resolve(url: &str) -> Option<String> {
            resolve_facebook_shim_url(&url::Url::parse(url).expect("test url must parse"))
        }

        #[test]
        fn resolves_facebook_and_messenger_shims_to_real_url() {
            assert_eq!(
                resolve("https://l.facebook.com/l.php?u=https%3A%2F%2Fexample.com%2Fpage"),
                Some("https://example.com/page".to_string())
            );
            assert_eq!(
                resolve("https://l.messenger.com/l.php?u=https%3A%2F%2Fexample.com"),
                Some("https://example.com".to_string())
            );
        }

        #[test]
        fn ignores_non_shim_urls() {
            assert_eq!(resolve("https://example.com/page"), None);
            assert_eq!(resolve("https://l.facebook.com/other"), None);
            assert_eq!(resolve("https://facebook.com/profile.php"), None);
        }

        #[test]
        fn rejects_shims_without_or_with_non_http_targets() {
            assert_eq!(resolve("https://l.facebook.com/l.php"), None);
            assert_eq!(resolve("https://l.facebook.com/l.php?e=1"), None);
            assert_eq!(
                resolve("https://l.facebook.com/l.php?u=javascript%3Aalert(1)"),
                None
            );
        }
    }

    mod window_open_shim_guard {
        use super::super::{WEBSOCKET_LOGGER_SCRIPT, WINDOW_OPEN_OVERRIDE_SCRIPT};

        #[test]
        fn websocket_logger_preserves_native_identity_contract() {
            assert!(
                WEBSOCKET_LOGGER_SCRIPT
                    .contains("window.WebSocket = function WebSocket(url, protocols)"),
                "WebSocket override must be a named wrapper function so .name stays \"WebSocket\""
            );
            assert!(
                WEBSOCKET_LOGGER_SCRIPT.contains("window.WebSocket.prototype = _origWebSocket.prototype"),
                "WebSocket override must share the native prototype so prototype-identity checks pass"
            );
            assert!(
                WEBSOCKET_LOGGER_SCRIPT.contains("if (!new.target) {"),
                "WebSocket override must preserve the native constructor contract (TypeError without new)"
            );
            assert!(
                WEBSOCKET_LOGGER_SCRIPT.contains("window.WebSocket.__proto__ = _origWebSocket"),
                "WebSocket override must inherit the native constructor chain so static constants resolve"
            );
        }

        #[test]
        fn js_shim_resolver_validates_http_s_scheme() {
            let start = WINDOW_OPEN_OVERRIDE_SCRIPT
                .find("function extractLinkShimUrl(urlStr)")
                .expect("extractLinkShimUrl helper missing");
            let end = WINDOW_OPEN_OVERRIDE_SCRIPT[start..]
                .find("function openExternal(")
                .map(|offset| start + offset)
                .expect("openExternal must follow the shim resolver");
            let helper = &WINDOW_OPEN_OVERRIDE_SCRIPT[start..end];
            let prefix_start = WINDOW_OPEN_OVERRIDE_SCRIPT
                .find("var isOpenHttp = parsedOpen")
                .expect("scheme-agnostic open gate missing");
            let prefix_end = WINDOW_OPEN_OVERRIDE_SCRIPT[prefix_start..]
                .find("if (isOpenHttp)")
                .map(|offset| prefix_start + offset)
                .expect("isOpenHttp must be consumed right after its definition");
            let gate = &WINDOW_OPEN_OVERRIDE_SCRIPT[prefix_start..prefix_end];
            assert!(
                gate.contains("parsedOpen.protocol === 'http:'"),
                "window.open gate must compare the parsed protocol, not case-sensitive startsWith prefixes"
            );
            assert!(
                gate.contains("parsedOpen.protocol === 'https:'"),
                "window.open gate must accept the https: protocol from the URL parser"
            );
            assert!(
                helper.contains(
                    "if (target === null) {\n                    return null;\n                }"
                ),
                "shim without a `u` param must return null (not-a-shim), not false"
            );
            assert!(
                helper.contains("return false;"),
                "invalid shim must be distinguishable from \"not a shim\" (null) so the window.open path can drop it before on_new_window creates an embedded popup"
            );
            assert!(
                WINDOW_OPEN_OVERRIDE_SCRIPT.contains(
                    "var shimRealUrl = extractLinkShimUrl(dest);",
                ),
                "the blank-open popup proxy must resolve/validate shim URLs before invoking the open_popup IPC command (no on_navigation there)"
            );
            assert!(
                WINDOW_OPEN_OVERRIDE_SCRIPT
                    .contains("[CallPopup] invalid link shim — popup open dropped:",),
                "the blank-open popup proxy must drop invalid shims entirely"
            );
            assert_eq!(
                WINDOW_OPEN_OVERRIDE_SCRIPT
                    .matches("shimRealUrl === false")
                    .count(),
                1,
                "the blank-open popup proxy must apply the invalid-shim sentinel exactly once before invoking open_popup"
            );
            assert!(
                helper.contains("new URL(target)"),
                "window.open shim resolver must validate the target via URL parse (schemes are case-insensitive)"
            );
            assert!(
                helper.contains("targetUrl.protocol === 'https:'"),
                "window.open shim resolver must require an https: protocol"
            );
            assert!(
                helper.contains("targetUrl.protocol === 'http:'"),
                "window.open shim resolver must require an http: protocol"
            );
        }

        #[test]
        fn popup_handlers_apply_shared_shim_policy() {
            const SOURCE: &str = include_str!("lib.rs");
            assert!(SOURCE.contains("fn popup_shim_decision("));
            assert_eq!(
                SOURCE.matches("popup_shim_decision(").count(),
                5,
                "on_new_window (main + nested) must call the shared popup_shim_decision helper (call sites + test needles)"
            );
        }

        #[test]
        fn external_open_falls_back_to_navigation_when_ipc_fails() {
            assert!(
                WINDOW_OPEN_OVERRIDE_SCRIPT.contains("function openExternalFallback("),
                "openExternal must have a navigation fallback for missing/rejected IPC"
            );
            assert!(
                WINDOW_OPEN_OVERRIDE_SCRIPT.contains("https://l.facebook.com/l.php?u="),
                "the fallback must navigate through the link shim so on_navigation opens the \
                 system browser even for allowlisted targets (google.com, localhost)"
            );
            assert!(
                WINDOW_OPEN_OVERRIDE_SCRIPT.contains("encodeURIComponent(urlStr)"),
                "the fallback must encode the target into the shim's `u` parameter"
            );
            assert!(
                WINDOW_OPEN_OVERRIDE_SCRIPT.contains("typeof invoke !== 'function'"),
                "openExternal must detect a missing Tauri IPC bridge instead of silently swallowing the click"
            );
            assert!(
                WINDOW_OPEN_OVERRIDE_SCRIPT.contains("pending.catch(function(e)"),
                "openExternal must consume a rejected open_external invoke and use the fallback"
            );
        }

        #[test]
        fn download_resolves_extension_before_the_save_dialog() {
            let fetch_pos = WINDOW_OPEN_OVERRIDE_SCRIPT
                .find("var response = await fetch(blobUrl)")
                .expect("download helper must fetch the blob");
            let dialog_pos = WINDOW_OPEN_OVERRIDE_SCRIPT
                .find("invoke('pick_save_path'")
                .expect("download helper must open the save dialog");
            assert!(
                fetch_pos < dialog_pos,
                "the MIME-derived extension must be resolved before pick_save_path so the \
                 approved path is written unchanged"
            );
            assert!(
                !WINDOW_OPEN_OVERRIDE_SCRIPT.contains("path += ext"),
                "the path must never be rewritten after save-dialog approval"
            );
        }
    }

    mod offline_snapshot_viewer {
        use super::super::build_offline_snapshot_inject;

        #[test]
        fn renders_cached_snapshot_in_a_sandboxed_iframe() {
            let script = build_offline_snapshot_inject(
                "<!doctype html><html><head><title>x</title></head><body>hi</body></html>",
                "Offline",
            );
            assert!(
                script.contains("frame.setAttribute('sandbox', '')"),
                "cached snapshots must render in a fully sandboxed iframe: they contain remote \
                 HTML and must not execute scripts with local-origin IPC privileges"
            );
            assert!(
                script.contains("frame.srcdoc = snapshot"),
                "the snapshot must be assigned via srcdoc, not document.write"
            );
            assert!(
                !script.contains("document.write"),
                "document.write would execute snapshot scripts in the local loading page"
            );
            assert!(
                script.contains("https://www.messenger.com/"),
                "a <base> is needed so snapshot assets do not resolve against tauri://localhost"
            );
            assert!(
                script.contains("Offline"),
                "the offline banner text must still be included"
            );
        }
    }

    mod crash_counter_reset {
        use super::super::{crash_count_before_next_attempt, CRASH_COUNT_RESET_AFTER};

        #[test]
        fn keeps_count_without_a_stable_page() {
            assert_eq!(crash_count_before_next_attempt(2, None), 2);
        }

        #[test]
        fn keeps_count_before_stability_window_elapses() {
            assert_eq!(
                crash_count_before_next_attempt(
                    2,
                    Some(CRASH_COUNT_RESET_AFTER - std::time::Duration::from_secs(1))
                ),
                2
            );
        }

        #[test]
        fn resets_count_after_uninterrupted_stability() {
            assert_eq!(
                crash_count_before_next_attempt(2, Some(CRASH_COUNT_RESET_AFTER)),
                0
            );
        }
    }

    mod last_url_write_coordinator {
        use super::super::LastUrlWriteCoordinator;

        #[test]
        fn accepts_current_write_token() {
            let coordinator = LastUrlWriteCoordinator::default();
            assert!(coordinator.is_current(coordinator.token()));
        }

        #[test]
        fn rejects_token_captured_before_crash_invalidation() {
            let coordinator = LastUrlWriteCoordinator::default();
            let stale_token = coordinator.token();

            coordinator.invalidate();

            assert!(!coordinator.is_current(stale_token));
        }
    }

    mod console_error_logger {
        use super::super::{CONSOLE_ERROR_LOGGER_SCRIPT, DIAGNOSTIC_TELEMETRY_SCRIPT};

        #[test]
        fn leaves_unhandled_rejection_capture_to_diagnostic_telemetry() {
            assert!(
                DIAGNOSTIC_TELEMETRY_SCRIPT.contains("addEventListener('unhandledrejection'"),
                "diagnostic telemetry must retain unhandled-rejection coverage"
            );
            assert!(
                !CONSOLE_ERROR_LOGGER_SCRIPT.contains("addEventListener('unhandledrejection'"),
                "console logger must not duplicate the rejection hook that crashes WKWebView"
            );
        }
    }

    mod log_formatting {
        use super::super::{format_log_line, is_prunable_archived_log, LOG_RETENTION_DAYS};
        use chrono::{FixedOffset, TimeZone};

        #[test]
        fn format_matches_plugin_default_layout() {
            // +02:00 == CEST, the offset that was being dropped in favour of UTC.
            let tz = FixedOffset::east_opt(2 * 3600).unwrap();
            let ts = tz.with_ymd_and_hms(2026, 5, 31, 8, 43, 12).unwrap();
            let line = format_log_line(&ts, "messengerx", log::Level::Info, &"hello world");
            assert_eq!(line, "[2026-05-31][08:43:12][messengerx][INFO] hello world");
        }

        #[test]
        fn format_preserves_local_offset_clock_time() {
            // Same instant, two zones — the formatted wall-clock must differ,
            // proving we render the supplied local time rather than UTC.
            let utc = chrono::Utc
                .with_ymd_and_hms(2026, 5, 31, 6, 43, 12)
                .unwrap();
            let cest = utc.with_timezone(&FixedOffset::east_opt(2 * 3600).unwrap());
            let line = format_log_line(&cest, "t", log::Level::Warn, &"m");
            assert_eq!(line, "[2026-05-31][08:43:12][t][WARN] m");
        }

        #[test]
        fn active_log_is_never_prunable() {
            let max = LOG_RETENTION_DAYS * 24 * 60 * 60;
            // The live file has no `_` after the prefix, even when very old.
            assert!(!is_prunable_archived_log(
                "messengerx.log",
                "messengerx",
                max + 1,
                max
            ));
        }

        #[test]
        fn old_archive_is_prunable() {
            let max = LOG_RETENTION_DAYS * 24 * 60 * 60;
            assert!(is_prunable_archived_log(
                "messengerx_2026-05-20_08-43-12.log",
                "messengerx",
                max + 1,
                max
            ));
        }

        #[test]
        fn recent_archive_is_kept() {
            let max = LOG_RETENTION_DAYS * 24 * 60 * 60;
            assert!(!is_prunable_archived_log(
                "messengerx_2026-05-30_08-43-12.log",
                "messengerx",
                max - 1,
                max
            ));
        }

        #[test]
        fn unrelated_file_is_never_pruned() {
            let max = LOG_RETENTION_DAYS * 24 * 60 * 60;
            assert!(!is_prunable_archived_log(
                "other.log",
                "messengerx",
                max + 999,
                max
            ));
        }
    }

    mod translocation {
        use super::super::is_translocated_path;

        #[test]
        fn translocated_path_is_detected() {
            assert!(is_translocated_path(
                "/private/var/folders/cd/abc123/d/AppTranslocation/1234-UUID/d/Messenger X.app/Contents/MacOS/messengerx"
            ));
        }

        #[test]
        fn real_applications_path_is_not_translocated() {
            assert!(!is_translocated_path(
                "/Applications/Messenger X.app/Contents/MacOS/messengerx"
            ));
        }

        #[test]
        fn local_debug_build_path_is_not_translocated() {
            assert!(!is_translocated_path(
                "/Users/dev/project/src-tauri/target/debug/bundle/macos/Messenger X.app/Contents/MacOS/messengerx"
            ));
        }

        #[test]
        fn empty_path_is_not_translocated() {
            assert!(!is_translocated_path(""));
        }
    }

    mod sender_hint_cache {
        use super::super::{SenderHintCache, SENDER_HINT_RETAIN};
        use std::time::{Duration, Instant};

        #[test]
        fn default_cache_is_empty() {
            let c = SenderHintCache::default();
            assert!(c.live.is_none());
            assert!(c.retained.is_none());
        }

        #[test]
        fn live_take_then_retained_promotion_round_trip() {
            let mut c = SenderHintCache {
                live: Some((1, "Alice".into(), Instant::now())),
                ..Default::default()
            };
            // Simulate worker promotion path.
            let taken = c.live.take().expect("live present");
            assert_eq!(taken.1, "Alice");
            c.retained = Some((taken.1.clone(), Instant::now()));
            assert!(c.live.is_none());
            let (sender, _) = c.retained.as_ref().expect("retained set");
            assert_eq!(sender, "Alice");
        }

        #[test]
        fn retained_ttl_is_long_enough_to_cover_typing_pause() {
            // Phase M design: a typical typing pause + reply burst should
            // remain inside the retain window so the rearm fire reuses the
            // sender.  Guard against accidental shrinkage to e.g. 1 s.
            assert!(
                SENDER_HINT_RETAIN >= Duration::from_secs(5),
                "retain window must cover typical typing pause (>= 5s)"
            );
            // Also guard against accidental growth that would risk
            // misattributing a later message from a different conversation.
            assert!(
                SENDER_HINT_RETAIN <= Duration::from_secs(30),
                "retain window must stay short enough to avoid cross-conv attribution"
            );
        }

        #[test]
        fn retained_expiry_check_uses_consumed_at_age() {
            // Stamp consumed_at far in the past — outside retain window.
            let stale = Instant::now() - SENDER_HINT_RETAIN - Duration::from_secs(1);
            let c = SenderHintCache {
                retained: Some(("Bob".into(), stale)),
                ..Default::default()
            };
            let (_sender, consumed_at) = c.retained.as_ref().unwrap();
            assert!(
                consumed_at.elapsed() > SENDER_HINT_RETAIN,
                "stale retained entry must be detected as expired"
            );
        }
    }

    mod windows_startup_activation {
        const SOURCE: &str = include_str!("lib.rs");

        #[test]
        fn windows_startup_activation_runs_in_ready_event() {
            // Assert a contiguous three-line snippet so the test cannot be
            // satisfied by other RunEvent::Ready matches (e.g. the diagnostic
            // log block that runs on all platforms) or by the Windows guard
            // and Ready match existing independently in unrelated locations.
            assert!(
                SOURCE.contains(
                    "if cfg!(target_os = \"windows\") {\n                if let tauri::RunEvent::Ready = event {\n                    if let Some(window) = app_handle.get_webview_window(\"main\")"
                ),
                "Windows startup activation must remain inside RunEvent::Ready, \
                 guarded by if cfg!(target_os = \"windows\"), and must call \
                 app_handle.get_webview_window(\"main\")"
            );
        }

        #[test]
        fn startup_minimized_preference_stays_guarded_via_initial_visibility() {
            assert!(
                SOURCE.contains(".visible(!settings.start_minimized)"),
                "main window creation must keep start_minimized visibility guard"
            );
            assert!(
                SOURCE.contains("matches!(window.is_visible(), Ok(true))"),
                "Windows Ready activation must only run for initially visible windows"
            );
        }
    }

    #[cfg(target_os = "linux")]
    mod linux_runtime {
        use super::super::{configure_linux_runtime_env, LINUX_APPIMAGE_ENV_OVERRIDES};
        use std::env;
        use std::sync::{Mutex, OnceLock};

        fn env_lock() -> &'static Mutex<()> {
            static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
            ENV_LOCK.get_or_init(|| Mutex::new(()))
        }

        fn managed_env_keys() -> Vec<&'static str> {
            let mut keys: Vec<&'static str> = LINUX_APPIMAGE_ENV_OVERRIDES
                .iter()
                .map(|(key, _)| *key)
                .collect();
            keys.push("APPIMAGE");
            keys
        }

        struct EnvRestoreGuard {
            original: Vec<(&'static str, Option<String>)>,
        }

        impl EnvRestoreGuard {
            fn capture(keys: &[&'static str]) -> Self {
                Self {
                    original: keys.iter().map(|key| (*key, env::var(key).ok())).collect(),
                }
            }
        }

        impl Drop for EnvRestoreGuard {
            fn drop(&mut self) {
                for (key, value) in &self.original {
                    match value {
                        Some(value) => unsafe { env::set_var(key, value) },
                        None => unsafe { env::remove_var(key) },
                    }
                }
            }
        }

        #[test]
        fn appimage_runtime_overrides_are_skipped_outside_appimage() {
            let _guard = env_lock().lock().unwrap();
            let keys = managed_env_keys();
            let _restore = EnvRestoreGuard::capture(&keys);

            for key in &keys {
                unsafe { env::remove_var(key) };
            }

            configure_linux_runtime_env();

            for (key, _) in LINUX_APPIMAGE_ENV_OVERRIDES.iter() {
                assert!(
                    env::var(key).is_err(),
                    "configure_linux_runtime_env() must not set {key} outside AppImage"
                );
            }
        }

        #[test]
        fn appimage_runtime_overrides_preserve_existing_operator_values() {
            let _guard = env_lock().lock().unwrap();
            let keys = managed_env_keys();
            let _restore = EnvRestoreGuard::capture(&keys);

            for key in &keys {
                unsafe { env::remove_var(key) };
            }
            unsafe { env::set_var("APPIMAGE", "/tmp/MessengerX.AppImage") };

            let preserved_key = LINUX_APPIMAGE_ENV_OVERRIDES[0].0;
            unsafe { env::set_var(preserved_key, "operator-provided-value") };

            configure_linux_runtime_env();

            for (key, expected_value) in LINUX_APPIMAGE_ENV_OVERRIDES.iter() {
                let actual_value = env::var(key)
                    .unwrap_or_else(|_| panic!("expected {key} to be set in AppImage"));

                if *key == preserved_key {
                    assert_eq!(
                        actual_value, "operator-provided-value",
                        "configure_linux_runtime_env() must preserve an existing {key} value"
                    );
                } else {
                    assert_eq!(
                        actual_value, *expected_value,
                        "configure_linux_runtime_env() must populate {key} from LINUX_APPIMAGE_ENV_OVERRIDES when it is unset"
                    );
                }
            }
        }
    }

    // The visibility-override script is Linux-only; gate the tests accordingly.
    #[cfg(target_os = "linux")]
    mod visibility_script {
        use super::super::VISIBILITY_OVERRIDE_SCRIPT;

        /// The script must default `_hidden` to `false` so that a normal
        /// foreground load has the correct state immediately, without waiting
        /// for the async IPC round-trip to complete.
        #[test]
        fn default_state_is_visible() {
            assert!(
                VISIBILITY_OVERRIDE_SCRIPT.contains("var _hidden = false"),
                "script must default _hidden to false (safe for foreground startup)"
            );
        }

        /// The script must expose the `__messengerx_set_visible` setter so that
        /// the Rust `WindowEvent::Focused` handler can update the flag at runtime.
        #[test]
        fn exposes_set_visible_function() {
            assert!(
                VISIBILITY_OVERRIDE_SCRIPT.contains("__messengerx_set_visible"),
                "script must define __messengerx_set_visible"
            );
        }

        /// The `visibilityState` property getter and the `visibilitychange` event
        /// dispatch must be present in the script.
        #[test]
        fn overrides_visibility_api_properties() {
            assert!(
                VISIBILITY_OVERRIDE_SCRIPT.contains("visibilityState"),
                "script must override visibilityState"
            );
            assert!(
                VISIBILITY_OVERRIDE_SCRIPT.contains("visibilitychange"),
                "script must dispatch visibilitychange event"
            );
        }

        /// Messenger may consult focus signals in addition to visibility,
        /// so the script must override `document.hasFocus()` and dispatch
        /// synthetic `focus` / `blur` events when the state changes.
        #[test]
        fn overrides_focus_api_properties() {
            assert!(
                VISIBILITY_OVERRIDE_SCRIPT.contains("hasFocus"),
                "script must override document.hasFocus"
            );
            assert!(
                VISIBILITY_OVERRIDE_SCRIPT.contains("'focus'"),
                "script must dispatch a synthetic focus event"
            );
            assert!(
                VISIBILITY_OVERRIDE_SCRIPT.contains("'blur'"),
                "script must dispatch a synthetic blur event"
            );
        }

        /// On every page load the script must invoke `get_window_focused` via
        /// the Tauri IPC bridge to resync `_hidden` from the real OS window
        /// state.  This prevents re-navigations (e.g. logout → login page)
        /// from inheriting a stale start-up preference.
        #[test]
        fn resyncs_from_ipc_on_page_load() {
            assert!(
                VISIBILITY_OVERRIDE_SCRIPT.contains("get_window_focused"),
                "script must invoke get_window_focused to resync state on each navigation"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Unread observer — read-in-place badge reconciliation regression tests
    // -----------------------------------------------------------------------
    mod unread_read_in_place {
        use super::super::UNREAD_OBSERVER_SCRIPT;

        /// The script must derive an unread count from the sidebar DOM so an
        /// in-place read can clear the badge even though Messenger keeps the
        /// `(N)` document.title prefix until the user navigates.
        #[test]
        fn counts_unread_threads_from_dom() {
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("function countUnreadThreadsFromDom"),
                "script must define countUnreadThreadsFromDom"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("function effectiveUnreadCount"),
                "script must define effectiveUnreadCount that reconciles title vs DOM"
            );
        }

        /// A LOWER DOM count is only trusted when the window is focused and the
        /// conversation list is present (returns -1 / unknown when absent), so a
        /// brand-new message while unfocused still notifies via the title count.
        /// A HIGHER DOM count is trusted regardless of focus for the multi-sender
        /// case covered below.
        #[test]
        fn dom_reconciliation_is_focus_gated_and_list_guarded() {
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("if (links.length === 0) return -1"),
                "countUnreadThreadsFromDom must return -1 when the list is absent"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("if (!focused) {"),
                "effectiveUnreadCount must fall back to the title when unfocused"
            );
        }

        /// The reconciliation latch must survive the window losing focus (so the
        /// badge does not re-raise from the still-stale title) yet yield to a
        /// genuinely new message detected by DOM unread-count rise even when the
        /// stale title does NOT change.
        #[test]
        fn latch_survives_unfocus_but_yields_to_new_message() {
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("reconciledTitleCount === titleCount"),
                "effectiveUnreadCount must honour the latch while the title is unchanged"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("function clearReconcileLatch"),
                "script must define clearReconcileLatch to invalidate the latch"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("domUnread >= 0 && domUnread > reconciledValue"),
                "latch must be invalidated when DOM unread count rises above the reconciled value"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("return domUnread;"),
                "latch invalidation must trust DOM count instead of stale title count"
            );
        }

        /// `resetActivityState()` must NOT clear the latch while the title still
        /// shows "(N)" — otherwise the next unfocused poll re-raises the badge
        /// from the stale title.  The latch may only be dropped once the title
        /// itself has returned to 0.
        #[test]
        fn reset_only_clears_latch_when_title_is_zero() {
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains(
                    "if (getUnreadCountFromTitle() <= 0) {\n            clearReconcileLatch();"
                ),
                "resetActivityState must guard clearReconcileLatch behind a title<=0 check"
            );
        }

        /// A second sender does not raise the window title past "(1)" (the title
        /// reflects the OPEN conversation only).  effectiveUnreadCount must use
        /// the higher DOM unread-thread count when the DOM shows more unread
        /// threads than the title, so Rust sees count_increased and fires.
        #[test]
        fn second_sender_uses_higher_dom_count() {
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("if (domUnread > titleCount) {"),
                "effectiveUnreadCount must raise the count when the DOM shows more unread threads than the title"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("[MultiSender]"),
                "the multi-sender DOM-over-title path must be diagnostically logged"
            );
        }

        /// The [MultiSender] diagnostic must be throttled so the 2 s poll does
        /// not log the same domUnread value repeatedly — otherwise the log file
        /// grows with identical lines every poll cycle.
        #[test]
        fn multisender_log_is_throttled() {
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("if (domUnread !== _lastMultiSenderDom)"),
                "MultiSender diagnostic must only fire when domUnread changes"
            );
            assert!(
                !UNREAD_OBSERVER_SCRIPT
                    .contains("if (domUnread > titleCount) {\n            clearReconcileLatch();"),
                "MultiSender branch must not reset the throttle before checking it"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("function clearLatchOnly"),
                "latch-only reset helper must keep throttle-safe reset logic in one place"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains(
                    "clearLatchOnly();\n            if (domUnread !== _lastMultiSenderDom)"
                ),
                "MultiSender branch must clear only the latch before throttle check"
            );
        }

        /// DOM unread scans must be scoped to a conversation-list root, not the
        /// entire document/body.  Otherwise broad role-link selectors can count
        /// unrelated controls in the active thread as unread conversations.
        #[test]
        fn thread_link_scan_is_scoped_to_conversation_list_root() {
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("function getConversationListRoot"),
                "script must resolve a trusted conversation-list root"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("var searchRoot = document;"),
                "getAllThreadLinks must search entire document when root detection is unreliable"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("function distinctHrefCount"),
                "conversation-list root inference must count distinct thread href identities"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("distinctHrefCount(roots[ri]) > 0"),
                "generic semantic roots must require real thread hrefs, not broad role links"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("function isChatListLabel"),
                "chat-list root detection must be locale-aware instead of hard-coding only English/Czech selectors"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("discussion")
                    && UNREAD_OBSERVER_SCRIPT.contains("conversa")
                    && UNREAD_OBSERVER_SCRIPT.contains("czat"),
                "chat-list root detection should cover common Messenger locales"
            );
            // Generic multi-family selector approach: the code queries inside
            // searchRoot (root when available, document as fallback) and uses
            // several selector families so it survives Facebook DOM changes.
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("var searchRoot = document;"),
                "getAllThreadLinks must always use document for reliable conversation discovery"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("var selectorFamilies = ["),
                "getAllThreadLinks must use a multi-family selector array for resilience"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT
                    .contains("searchRoot.querySelectorAll(selectorFamilies[si])"),
                "thread-link selectors must be issued against searchRoot"
            );
            // Navigation tabs must be filtered out by content heuristics, not
            // by hard-coding only English selectors.
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("function isNavigationTab"),
                "getAllThreadLinks must filter navigation tabs via isNavigationTab"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("'chats'")
                    && UNREAD_OBSERVER_SCRIPT.contains("'chaty'"),
                "navigation-tab filter must cover common Messenger locales"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("'marketplace'")
                    && UNREAD_OBSERVER_SCRIPT.contains("'žádosti'"),
                "navigation-tab filter must cover Czech locale tab names"
            );
            // De-duplicate by href for anchors, by text for everything else.
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("var key = isThreadAnchor")
                    && UNREAD_OBSERVER_SCRIPT.contains("'href:' + href")
                    && UNREAD_OBSERVER_SCRIPT.contains("|| ('idx:' + si + ':' + ni)"),
                "thread links must de-duplicate by href when anchor, by text otherwise"
            );
            assert!(
                !UNREAD_OBSERVER_SCRIPT.contains("titleFallback"),
                "title fallback must be removed — it shows open conversation name, not the actual sender"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("_lastKnownSender"),
                "getFirstUnreadSenderName must cache the last known sender for fallback"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("updateLastKnownSender"),
                "sender name extraction must update the last-known cache"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT
                    .contains("var isThreadAnchor = (tag === 'a') && (role === 'link')"),
                "<a> tags with role=link must be accepted as conversation anchors"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("'href:' + href"),
                "thread anchors must de-duplicate by href, not by empty textContent"
            );
        }

        /// getAllThreadLinks must include a DOM diagnostic function that logs
        /// the document structure on first call, so we can debug DOM changes.
        #[test]
        fn thread_links_include_dom_diagnostic() {
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("function logDomDiagnostic"),
                "getAllThreadLinks must include a DOM diagnostic helper"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("_mxDomDiagLogged"),
                "DOM diagnostic must use a guard to run only once per session"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("[Diag] === DOM Diagnostic Start ==="),
                "DOM diagnostic must have start marker"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("[Diag] Viewport:"),
                "DOM diagnostic must log viewport size"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("[Diag] Total scroll containers:"),
                "DOM diagnostic must log scroll container count"
            );
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains("[Diag] === DOM Diagnostic End ==="),
                "DOM diagnostic must have end marker"
            );
            assert!(
                !UNREAD_OBSERVER_SCRIPT.contains("save_dom_snapshot"),
                "the automatic unread scan must not persist full-page HTML: it can contain \
                 private conversations and previously survived logout/clear-data"
            );
        }

        /// Thread/body mutation batches must use the same effective count as the
        /// polling path; otherwise title=0/stale cases still fail to bump the
        /// mutation sequence and activity_sig remains unchanged.
        #[test]
        fn thread_mutation_path_uses_effective_count() {
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains(
                    "var currentCount = effectiveUnreadCount();\n            jlog('[ThreadMut]"
                ),
                "thread mutation batching must use effectiveUnreadCount before tryBumpThreadMutSeq"
            );
        }

        /// The activity snapshot (which feeds activity_sig) must be refreshed
        /// against the EFFECTIVE count, not the raw title — otherwise a second
        /// sender (title still "(1)"/absent) never builds a signature and the
        /// sig-change notification path stays permanently inactive.
        #[test]
        fn snapshot_refresh_uses_effective_count() {
            assert!(
                UNREAD_OBSERVER_SCRIPT.contains(
                    "function refreshActivitySnapshot() {\n        // Use the EFFECTIVE count"
                ),
                "refreshActivitySnapshot must derive its count from effectiveUnreadCount"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Logout script regression tests
    // -----------------------------------------------------------------------
    mod logout_script {
        use super::super::LOGOUT_CLEAR_SCRIPT;

        /// The script must attempt to clear cookies (the core privacy action).
        #[test]
        fn clears_cookies() {
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("document.cookie"),
                "logout script must touch document.cookie"
            );
        }

        /// The script must clear localStorage and sessionStorage.
        #[test]
        fn clears_storage() {
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("localStorage.clear()"),
                "logout script must clear localStorage"
            );
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("sessionStorage.clear()"),
                "logout script must clear sessionStorage"
            );
        }

        /// The script must reset the appearance override key in sessionStorage
        /// so the next login page shows the correct theme.
        #[test]
        fn resets_appearance_key() {
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("__mx_appearance"),
                "logout script must reset __mx_appearance"
            );
        }

        /// The script must navigate to messenger.com after clearing.
        #[test]
        fn navigates_to_messenger() {
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("https://www.messenger.com"),
                "logout script must redirect to messenger.com"
            );
        }

        /// Cookie expiry must use the RFC1123 GMT format (not UTC) for
        /// cross-WebView compatibility.
        #[test]
        fn cookie_expiry_uses_gmt() {
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("00:00:00 GMT"),
                "cookie expiry must use GMT format"
            );
            assert!(
                !LOGOUT_CLEAR_SCRIPT.contains("00:00:00 UTC"),
                "cookie expiry must not use UTC format"
            );
        }

        /// The cookie loop must guard against empty cookie names so that
        /// `document.cookie === ''` does not generate invalid assignments.
        #[test]
        fn skips_empty_cookie_names() {
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("if (!name) return"),
                "logout script must skip empty cookie names"
            );
        }

        /// The script must clear cookies for the current pathname and all
        /// parent path prefixes (e.g. `/messages/t/123`, `/messages/t`,
        /// `/messages`, `/`), not just `path=/`.  It must also try the
        /// trailing-slash variant of each prefix (e.g. `/messages/` is a
        /// distinct cookie identity from `/messages`).
        #[test]
        fn clears_cookie_path_variants() {
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("pathSegments"),
                "logout script must compute path segments"
            );
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("window.location.pathname"),
                "logout script must read current pathname"
            );
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("var pSlash = p + '/'"),
                "logout script must clear trailing-slash path variants"
            );
        }

        /// The cookie-domain loop must stop before the TLD to avoid
        /// assigning cookies to e.g. `domain=com`.
        #[test]
        fn stops_before_tld() {
            assert!(
                LOGOUT_CLEAR_SCRIPT.contains("hostParts.length > 1"),
                "cookie loop must stop before TLD"
            );
        }

        /// The script must be wrapped in an IIFE so that `var` bindings
        /// do not leak onto the global `window` object.
        #[test]
        fn wrapped_in_iife() {
            assert!(
                LOGOUT_CLEAR_SCRIPT.trim_start().starts_with("(function()"),
                "logout script must be wrapped in an IIFE"
            );
            assert!(
                LOGOUT_CLEAR_SCRIPT.trim_end().ends_with(")();"),
                "logout script IIFE must end with )();"
            );
        }
    }

    mod link_preview_script {
        use super::super::{
            build_link_preview_script, build_link_preview_toggle_script, LINK_PREVIEW_SCRIPT,
            SNAPSHOT_TRIGGER_SCRIPT, WINDOW_OPEN_OVERRIDE_SCRIPT,
        };

        #[test]
        fn scopes_to_message_articles_and_ignores_internal_hosts() {
            assert!(LINK_PREVIEW_SCRIPT.contains("var SELECTOR_ARTICLE = '[role=\"article\"]';"));
            assert!(
                LINK_PREVIEW_SCRIPT.contains("var SELECTOR_ATTACHMENT = 'a[href][aria-label]';")
            );
            assert!(LINK_PREVIEW_SCRIPT.contains("var ATTACHMENT_LABEL_PREFIXES = ["));
            for localized_prefix in [
                "'open attachment'",
                "'otevřít přílohu'",
                "'anhang öffnen'",
                "'ouvrir la pièce jointe'",
                "'abrir archivo adjunto'",
            ] {
                assert!(
                    LINK_PREVIEW_SCRIPT.contains(localized_prefix),
                    "missing localized attachment prefix {localized_prefix}"
                );
            }
            // Attachment lookups filter through the locale-aware predicate;
            // hidden-anchor restoration instead matches any marked anchor so a
            // changed aria-label cannot strand a hidden attachment.
            assert_eq!(
                LINK_PREVIEW_SCRIPT
                    .matches("!isAttachmentAnchor(a)")
                    .count(),
                4
            );
            assert!(LINK_PREVIEW_SCRIPT.contains("!isAttachmentAnchor(att)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function findHiddenAttachments(article, urlStr)"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("// Restoration must not depend on the localized aria-label still"));
            assert!(
                LINK_PREVIEW_SCRIPT.contains("label.indexOf(ATTACHMENT_LABEL_PREFIXES[i]) === 0")
            );
            assert!(LINK_PREVIEW_SCRIPT.contains("'messenger.com'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("'facebook.com'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("'fbcdn.net'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("'fbsbx.com'"));
            assert!(LINK_PREVIEW_SCRIPT.contains(
                "window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke"
            ));
            assert!(LINK_PREVIEW_SCRIPT.contains("invoke('fetch_link_preview', { url: url })"));
            assert!(LINK_PREVIEW_SCRIPT.contains("res.provider === 'fallback'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (!res || !res.title"));
        }

        #[test]
        fn detects_fallback_attachments_and_skips_rich_previews() {
            assert!(LINK_PREVIEW_SCRIPT.contains("function isFallbackAttachment(anchor, urlStr)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("anchor.querySelector('img, video')"));
            assert!(
                LINK_PREVIEW_SCRIPT.contains("if (att && !isFallbackAttachment(att, url)) return;")
            );
            assert!(LINK_PREVIEW_SCRIPT.contains("fallback.style.display = 'none';"));
            assert!(
                LINK_PREVIEW_SCRIPT.contains("fallback.setAttribute('data-mx-lp-hidden', '1');")
            );
        }

        #[test]
        fn reconciles_native_rich_previews_and_hides_fallbacks_durably() {
            // CSS attribute rule keeps hidden fallbacks hidden even if inline
            // styles are touched or a card is removed/re-inserted.
            assert!(
                LINK_PREVIEW_SCRIPT.contains("[data-mx-lp-hidden=\"1\"]{display:none!important;}")
            );
            // Multi-attachment awareness: any non-fallback attachment for the
            // URL wins over the injected card (a hidden fallback must not mask
            // a newly-arrived native rich preview).
            assert!(
                LINK_PREVIEW_SCRIPT.contains("function findFallbackAttachments(article, urlStr)")
            );
            assert!(LINK_PREVIEW_SCRIPT.contains("function hasNativeRichPreview(article, urlStr)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function removeCardsFor(article, urlStr)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function restoreFallback(fallback)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function hideFallback(fallback)"));
            // A hidden anchor that React upgraded in place (img/video added) is
            // no longer classified as fallback, so restoring must also unhide
            // attachments still carrying our data-mx-lp-hidden marker.
            assert!(LINK_PREVIEW_SCRIPT.contains("function findHiddenAttachments(article, urlStr)"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("if (a.getAttribute('data-mx-lp-hidden') !== '1') continue;"));
            // Every attachment anchor URL is a reconciliation candidate (not
            // only fallbacks) so a rich anchor that appeared in place of, or
            // next to, a fallback still reaches hasNativeRichPreview.
            assert!(LINK_PREVIEW_SCRIPT.contains("if (au) candidates[au.href] = true;"));
            assert!(!LINK_PREVIEW_SCRIPT.contains(
                "if (au && isFallbackAttachment(att, au.href)) candidates[au.href] = true;"
            ));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (hasCard(article, url)) {"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (hasNativeRichPreview(article, url)) {"));
            assert!(LINK_PREVIEW_SCRIPT.contains("removeCardsFor(article, url);"));
            // In-place upgraded hidden anchors (no longer fallback-classified)
            // are restored, while pure fallback anchors coexisting with a
            // native rich preview stay hidden instead of being revealed.
            assert!(LINK_PREVIEW_SCRIPT.contains(
                "if (!isFallbackAttachment(hiddenAnchors[d], url)) restoreFallback(hiddenAnchors[d]);"
            ));
            assert!(!LINK_PREVIEW_SCRIPT.contains("restorable"));
            // Only re-hide remnants of a card we injected (already marked
            // hidden); never hide a visible native fallback we did not hide.
            assert!(!LINK_PREVIEW_SCRIPT.contains(
                "for (var f = 0; f < fallbackAnchors.length; f++) hideFallback(fallbackAnchors[f]);"
            ));
            assert!(LINK_PREVIEW_SCRIPT.contains(
                "if (fallbackAnchors[f].getAttribute('data-mx-lp-hidden') === '1') hideFallback(fallbackAnchors[f]);"
            ));
            assert!(LINK_PREVIEW_SCRIPT.contains("hideFallback(fallbackAnchors[f]);"));
            assert!(
                LINK_PREVIEW_SCRIPT.contains("if (hasNativeRichPreview(article, urlStr)) return;")
            );
            // Existing card + stripped hidden attribute: re-hide every matching
            // fallback without refetching.
            assert!(LINK_PREVIEW_SCRIPT.contains("hideFallback(fallbackAnchors[h]);"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("if (fallback.getAttribute('data-mx-lp-hidden') !== '1') {"));
            // Observer watches the hidden attribute so React stripping it
            // triggers a reconciliation scan, plus in-place attachment
            // text/href/aria-label changes inside message articles.
            assert!(LINK_PREVIEW_SCRIPT
                .contains("attributeFilter: ['data-mx-lp-hidden', 'href', 'aria-label']"));
            assert!(LINK_PREVIEW_SCRIPT.contains("characterData: true"));
            assert!(LINK_PREVIEW_SCRIPT.contains("m.type === 'characterData'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("m.attributeName === 'data-mx-lp-hidden'"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("m.attributeName === 'href' || m.attributeName === 'aria-label'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("textParent.closest(SELECTOR_ARTICLE)"));
            // Stale cards are removed when a message edit replaces its links.
            assert!(LINK_PREVIEW_SCRIPT.contains("function removeStaleCards(article, candidates)"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("Object.prototype.hasOwnProperty.call(candidates, cardUrl)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("removeStaleCards(article, candidates);"));
            // When neither a card nor a native rich preview remains, hidden
            // fallback anchors are restored before waiting/retrying. Marked
            // anchors whose URL/label no longer qualifies are restored too.
            assert!(
                LINK_PREVIEW_SCRIPT.contains("function restoreHiddenFallbacks(article, urlStr)")
            );
            assert!(LINK_PREVIEW_SCRIPT.contains("restoreHiddenFallbacks(article, url);"));
            assert!(
                LINK_PREVIEW_SCRIPT.contains("function restoreInvalidHiddenAttachments(article)")
            );
            assert!(LINK_PREVIEW_SCRIPT.contains("restoreInvalidHiddenAttachments(article);"));
            // Per-message distinct attempted URLs include failures; failure
            // deadlines live outside the evictable preview cache; resolved
            // previews inject immediately before cache eviction.
            assert!(LINK_PREVIEW_SCRIPT.contains("var articleAttempted = new WeakMap();"));
            assert!(LINK_PREVIEW_SCRIPT.contains("var failureUntil = new Map();"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function recordFailureDeadline(url, until)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function failureDeadlineActive(url)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (attemptedSet.has(url)) return;"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("if (attemptedSet.size >= MAX_PREVIEWS_PER_MESSAGE) return;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("fetchPreview(url).then(function(preview) {"));
            assert!(LINK_PREVIEW_SCRIPT.contains("injectPreview(article, url, preview);"));
            // Snapshots serialize a cleaned clone: no cards/thumbnails/style
            // and hidden fallback anchors restored.
            assert!(SNAPSHOT_TRIGGER_SCRIPT.contains("document.documentElement.cloneNode(true)"));
            assert!(SNAPSHOT_TRIGGER_SCRIPT.contains("removeChild(cards[i])"));
            assert!(SNAPSHOT_TRIGGER_SCRIPT.contains("removeChild(style)"));
            assert!(
                SNAPSHOT_TRIGGER_SCRIPT.contains("hidden[j].removeAttribute('data-mx-lp-hidden')")
            );
            assert!(SNAPSHOT_TRIGGER_SCRIPT.contains("hidden[j].style.display = '';"));
        }

        #[test]
        fn injects_idempotent_cards_with_safe_rendering() {
            assert!(LINK_PREVIEW_SCRIPT.contains("var SELECTOR_CARD = '[data-mx-link-preview]';"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function createCard(preview, urlStr)"));
            // Marker uses the normalized scan key URL so reconciliation by
            // URL key stays idempotent even when provider echoes a variant.
            assert!(
                LINK_PREVIEW_SCRIPT.contains("link.setAttribute('data-mx-link-preview', urlStr);")
            );
            assert!(LINK_PREVIEW_SCRIPT
                .contains("/^data:image\\/(jpeg|png|webp);base64,/i.test(preview.imageDataUrl)"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("var displayHost = safeHost(preview.url).replace(/^www\\./, '');"));
            assert!(
                LINK_PREVIEW_SCRIPT.contains("title.textContent = preview.title || displayHost;")
            );
            // Never let a page-supplied siteName replace the real hostname.
            assert!(LINK_PREVIEW_SCRIPT.contains(
                "var siteName = String(preview.siteName || '').trim().replace(/^www\\./i, '');"
            ));
            assert!(LINK_PREVIEW_SCRIPT.contains(
                "domain.textContent = siteName && siteName.toLowerCase() !== displayHost.toLowerCase()"
            ));
            assert!(LINK_PREVIEW_SCRIPT.contains("? displayHost + ' · ' + siteName"));
            assert!(!LINK_PREVIEW_SCRIPT.contains("domain.textContent = preview.siteName ||"));
            assert!(LINK_PREVIEW_SCRIPT.contains("desc.textContent = preview.description;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("MAX_PREVIEWS_PER_MESSAGE = 3"));
            assert!(LINK_PREVIEW_SCRIPT.contains("SETTLE_MS = 1000"));
            assert!(!LINK_PREVIEW_SCRIPT.contains("innerHTML"));
            // Preview cards route clicks through open_external + link-shim
            // fallback, so allowlisted hosts (docs.google.com) open externally.
            assert!(WINDOW_OPEN_OVERRIDE_SCRIPT.contains("window.__mxOpenExternal = openExternal;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("link.addEventListener('click', function(e) {"));
            assert!(LINK_PREVIEW_SCRIPT.contains("window.__mxOpenExternal(dest)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("openCardExternalFallback(dest)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("invoke('open_external', { url: urlStr })"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("'https://l.facebook.com/l.php?u=' + encodeURIComponent(urlStr)"));
        }

        #[test]
        fn card_styles_respect_light_and_dark_theme() {
            // Explicit palette instead of color:inherit — the card can be
            // attached outside Messenger's colored text span and otherwise
            // inherits dark text on the dark theme card background.
            assert!(LINK_PREVIEW_SCRIPT.contains("background:rgba(0,0,0,.06);color:#1c1e21;"));
            assert!(LINK_PREVIEW_SCRIPT.contains(
                ".__fb-dark-mode .mx-link-preview{background:rgba(255,255,255,.10);color:#f0f2f5;}"
            ));
            assert!(LINK_PREVIEW_SCRIPT.contains(
                ".__fb-dark-mode .mx-link-preview:hover{background:rgba(255,255,255,.16);}"
            ));
            assert!(LINK_PREVIEW_SCRIPT.contains(
                ".__fb-dark-mode .mx-link-preview__domain,.__fb-dark-mode .mx-link-preview__desc{color:rgba(240,242,245,.72);}"
            ));
            assert!(!LINK_PREVIEW_SCRIPT.contains("color:inherit"));
            assert!(!LINK_PREVIEW_SCRIPT.contains("opacity:.7"));
        }

        #[test]
        fn shields_clicks_from_dom_traversal_and_reuses_cache() {
            assert!(LINK_PREVIEW_SCRIPT.contains("target = '_blank'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("rel = 'noreferrer noopener nofollow'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("SUCCESS_TTL_MS = 30 * 60 * 1000"));
            assert!(LINK_PREVIEW_SCRIPT.contains("FAIL_TTL_MS = 5 * 60 * 1000"));
            assert!(LINK_PREVIEW_SCRIPT.contains("TRANSIENT_FAIL_TTL_MS = 15 * 1000"));
            assert!(LINK_PREVIEW_SCRIPT.contains("reason.indexOf('link previews disabled') >= 0"));
            assert!(LINK_PREVIEW_SCRIPT.contains("reason.indexOf('timeout') >= 0"));
            assert!(LINK_PREVIEW_SCRIPT.contains("reason.indexOf('timed out') >= 0"));
            assert!(LINK_PREVIEW_SCRIPT.contains("reason.indexOf('queue') >= 0"));
            assert!(LINK_PREVIEW_SCRIPT.contains("inflight.has(url)"));
            // findBubble must return the NEAREST ancestor with background or
            // border radius instead of overwriting with outer ancestors.
            assert!(LINK_PREVIEW_SCRIPT.contains("if (hasBg || radius > 0) return el;"));
            assert!(!LINK_PREVIEW_SCRIPT.contains("best = el"));
        }

        #[test]
        fn bounds_cache_memory_prunes_expired_and_touches_lru() {
            assert!(LINK_PREVIEW_SCRIPT.contains("MAX_CACHE_ENTRIES = 200"));
            assert!(LINK_PREVIEW_SCRIPT.contains("var MAX_CACHE_CHARS = 8 * 1024 * 1024;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("var cacheChars = 0;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function cacheEntrySize(entry)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("return 256 + String(p.url || '').length"));
            assert!(LINK_PREVIEW_SCRIPT.contains("String(p.imageDataUrl || '').length"));
            assert!(LINK_PREVIEW_SCRIPT.contains("return 128;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function cacheDelete(url)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("cacheChars -= entry.chars || 0;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("entry.chars = cacheEntrySize(entry);"));
            // Expired loaded/failed entries are pruned before eviction.
            assert!(LINK_PREVIEW_SCRIPT
                .contains("(existing.status === 'loaded' && now - existing.at > SUCCESS_TTL_MS)"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("(existing.status === 'failed' && now > existing.until)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (expired) cacheDelete(key);"));
            // Oldest entries are evicted until both entry and char budgets fit.
            assert!(LINK_PREVIEW_SCRIPT.contains("previewCache.size >= MAX_CACHE_ENTRIES"));
            assert!(LINK_PREVIEW_SCRIPT.contains("cacheChars + entry.chars > MAX_CACHE_CHARS"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (first === undefined) break;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("cacheChars += entry.chars;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (previewCache.has(url)) cacheDelete(url);"));
            // Valid hits are re-inserted as newest (LRU) without touching cacheChars.
            assert!(LINK_PREVIEW_SCRIPT
                .contains("previewCache.delete(url);\n            previewCache.set(url, entry);"));
            assert!(!LINK_PREVIEW_SCRIPT.contains("previewCache.delete(first)"));
        }

        #[test]
        fn settles_per_article_url_and_upgrades_timers() {
            // Settle window is tracked per (article, URL), not per article.
            assert!(LINK_PREVIEW_SCRIPT.contains("var articleSettled = new WeakMap();"));
            assert!(LINK_PREVIEW_SCRIPT.contains("settleMap[url] = now;"));
            assert!(!LINK_PREVIEW_SCRIPT.contains("articleSeenAt"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function articleSettleMap(article)"));
            // Earliest remaining wait is clamped to 50..1100 ms.
            assert!(LINK_PREVIEW_SCRIPT.contains("function noteWait(ms)"));
            assert!(LINK_PREVIEW_SCRIPT.contains("Math.max(50, Math.min(1100, ms))"));
            assert!(LINK_PREVIEW_SCRIPT.contains("noteWait(SETTLE_MS + 50);"));
            // An earlier scan request replaces a later pending timer.
            assert!(LINK_PREVIEW_SCRIPT.contains("scanTimerAt"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (scanTimerAt <= due) return;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("clearTimeout(scanTimer);"));
            assert!(LINK_PREVIEW_SCRIPT.contains(": SCAN_DEBOUNCE_MS;"));
        }

        #[test]
        fn caps_pending_preview_work_per_message() {
            // Slots account for existing cards AND in-flight/queued fetches.
            assert!(LINK_PREVIEW_SCRIPT.contains("var articlePending = new WeakMap();"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("MAX_PREVIEWS_PER_MESSAGE - cardCount - pendingSet.size"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (slots <= 0) return;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (pendingSet.has(url)) return;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("pendingSet.add(url);"));
            assert!(LINK_PREVIEW_SCRIPT.contains("pendingSet.delete(url);"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function articlePendingSet(article)"));
        }

        #[test]
        fn reduces_observer_load_and_handles_invoke_failures() {
            assert!(LINK_PREVIEW_SCRIPT.contains("var SCAN_DEBOUNCE_MS = 600;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("scheduleScan(SCAN_DEBOUNCE_MS);"));
            // Avoid forced-layout innerText reads; textContent only.
            assert!(!LINK_PREVIEW_SCRIPT.contains("innerText"));
            // One-time diagnostic so a selector miss is visible in logs; wait
            // for the first scan that actually sees articles (React mounts late).
            assert!(LINK_PREVIEW_SCRIPT.contains("var initialScanLogged = false;"));
            assert!(
                LINK_PREVIEW_SCRIPT.contains("if (!initialScanLogged && articles.length > 0) {")
            );
            assert!(LINK_PREVIEW_SCRIPT.contains("initial scan articles=' + articles.length"));
            // Synchronous invoke throws / non-promise returns are contained
            // and cached as failures with a safe reason string.
            assert!(LINK_PREVIEW_SCRIPT.contains("typeof raw.then !== 'function'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("reason=' + String(err).slice(0, 80)"));
            assert!(
                LINK_PREVIEW_SCRIPT.contains("raw = invoke('fetch_link_preview', { url: url });")
            );
            // Missing IPC must cache a failure too; otherwise the pending
            // cleanup would reschedule scan(0) into a tight retry loop.
            assert!(LINK_PREVIEW_SCRIPT.contains("reason=no-ipc"));
        }

        #[test]
        fn script_is_wired_into_main_window_and_log_summary() {
            let source = super::production_source();
            assert!(!source.contains("fn script_is_wired_into_main_window_and_log_summary"));
            assert!(source.contains(
                "let link_preview_script = build_link_preview_script(settings.link_previews_enabled);"
            ));
            assert!(source.contains(".initialization_script(&link_preview_script);"));
            assert!(source.contains("link_preview_script_label"));
            assert!(source.contains("linkPreview(disabled)"));
            assert!(source.contains("\"link_previews_enabled\" =>"));
            assert!(source.contains("apply_link_previews_toggle(handle, checked)"));
            assert!(source.contains("apply_link_previews_toggle(&h, checked)"));
            assert!(source.contains("link_previews_c.set_checked(!checked)"));
            assert!(source.contains("commands::get_link_previews_enabled"));
            assert!(source.contains("fn build_link_preview_toggle_script(enabled: bool) -> String"));
            assert!(source.contains("window.__mxSetLinkPreviewsEnabled({});"));
        }

        #[test]
        fn link_preview_script_respects_privacy_toggle() {
            let enabled = build_link_preview_script(true);
            assert!(enabled.contains("window.__mxLinkPreviewsInitialEnabled = true;"));
            assert!(enabled.ends_with(LINK_PREVIEW_SCRIPT));
            let disabled = build_link_preview_script(false);
            assert!(disabled.contains("window.__mxLinkPreviewsInitialEnabled = false;"));
            assert!(disabled.ends_with(LINK_PREVIEW_SCRIPT));
            assert_eq!(
                build_link_preview_toggle_script(true),
                "if (typeof window.__mxSetLinkPreviewsEnabled === 'function') { window.__mxSetLinkPreviewsEnabled(true); }"
            );
            assert_eq!(
                build_link_preview_toggle_script(false),
                "if (typeof window.__mxSetLinkPreviewsEnabled === 'function') { window.__mxSetLinkPreviewsEnabled(false); }"
            );
            assert!(LINK_PREVIEW_SCRIPT
                .contains("var startupEnabled = window.__mxLinkPreviewsInitialEnabled !== false;"));
            assert!(LINK_PREVIEW_SCRIPT.contains("var previewsEnabled = false;"));
            assert!(!LINK_PREVIEW_SCRIPT.contains("sessionStorage.getItem('__mx_link_previews'"));
            assert!(LINK_PREVIEW_SCRIPT.contains("invoke('get_link_previews_enabled')"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function syncPreviewSetting()"));
            assert!(LINK_PREVIEW_SCRIPT.contains("syncPreviewSetting();"));
            assert!(LINK_PREVIEW_SCRIPT.contains("function setLinkPreviewsEnabled(enabled)"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("window.__mxSetLinkPreviewsEnabled = setLinkPreviewsEnabled;"));
            assert!(LINK_PREVIEW_SCRIPT
                .contains("if (entry && entry.status === 'failed') cacheDelete(key);"));
            assert!(LINK_PREVIEW_SCRIPT.contains("failureUntil.clear();"));
            assert!(LINK_PREVIEW_SCRIPT.contains("articleAttempted.delete(allArticles[a]);"));
            assert!(LINK_PREVIEW_SCRIPT.contains("if (!previewsEnabled) return;"));
            assert!(
                LINK_PREVIEW_SCRIPT.contains("if (!previewsEnabled) return Promise.resolve(null);")
            );
        }
    }

    /// Tauri 2.11.1+ rejects IPC requests from remote origins unless the
    /// invoked command is granted by a capability whose `remote.urls`
    /// matches the page.  App commands must additionally be declared in
    /// `build.rs`'s `AppManifest` so `allow-<command>` permissions exist.
    ///
    /// These tests keep the three lists in sync:
    ///   `generate_handler!` (rust) ↔ build.rs app manifest ↔ capabilities.
    mod app_command_acl {
        use std::collections::BTreeSet;

        const SOURCE: &str = include_str!("lib.rs");
        const BUILD_RS: &str = include_str!("../build.rs");
        const DEFAULT_CAPABILITY: &str = include_str!("../capabilities/default.json");
        const REMOTE_CAPABILITY: &str = include_str!("../capabilities/remote-webview.json");

        fn registered_commands() -> BTreeSet<String> {
            let start = SOURCE
                .find("generate_handler![")
                .expect("invoke_handler with generate_handler! must exist");
            let end = SOURCE[start..]
                .find(']')
                .map(|offset| start + offset)
                .expect("generate_handler! list must terminate");
            SOURCE[start..end]
                .split("commands::")
                .skip(1)
                .filter_map(|chunk| {
                    let name: String = chunk
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    (!name.is_empty()).then_some(name)
                })
                .collect()
        }

        fn manifest_commands() -> BTreeSet<String> {
            let start = BUILD_RS
                .find("let commands: &'static [&'static str] = &[")
                .expect("build.rs must declare the app command manifest");
            let end = BUILD_RS[start..]
                .find("];")
                .map(|offset| start + offset)
                .expect("app command manifest list must terminate");
            BUILD_RS[start..end]
                .split('"')
                .enumerate()
                .filter(|(index, _)| index % 2 == 1)
                .map(|(_, part)| part.to_owned())
                .collect()
        }

        fn js_invoked_commands() -> BTreeSet<String> {
            let mut commands = BTreeSet::new();
            // Match both `core.invoke(…)` and the aliased `invoke(…)` form
            // used by `openExternal` — otherwise a removed
            // `allow-open-external` grant would leave this test green.
            let needle = "invoke('";
            let mut rest = SOURCE;
            while let Some(start) = rest.find(needle) {
                let tail = &rest[start + needle.len()..];
                let name: String = tail
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    commands.insert(name);
                }
                rest = tail;
            }
            commands
        }

        fn allow_permission(command: &str) -> String {
            format!(
                "\"allow-{}\"",
                command.to_ascii_lowercase().replace('_', "-")
            )
        }

        #[test]
        fn every_registered_command_is_in_the_app_manifest() {
            let registered = registered_commands();
            let manifest = manifest_commands();
            let missing: Vec<_> = registered.difference(&manifest).cloned().collect();
            assert!(
                missing.is_empty(),
                "commands missing from build.rs AppManifest::commands: {missing:?} — \
                 remote-origin IPC for these commands will be rejected by ACL"
            );
            let extra: Vec<_> = manifest.difference(&registered).cloned().collect();
            assert!(
                extra.is_empty(),
                "build.rs lists commands that are not registered in invoke_handler: {extra:?}"
            );
        }

        #[test]
        fn every_registered_command_is_granted_locally() {
            for command in registered_commands() {
                assert!(
                    DEFAULT_CAPABILITY.contains(&allow_permission(&command)),
                    "capabilities/default.json must grant {} so local pages can invoke it",
                    allow_permission(&command)
                );
            }
        }

        #[test]
        fn every_js_invoked_command_is_granted_to_remote_pages() {
            let commands = js_invoked_commands();
            assert!(
                commands.contains("open_external"),
                "scanner must detect the aliased invoke('open_external') call in openExternal"
            );
            for command in commands {
                assert!(
                    REMOTE_CAPABILITY.contains(&allow_permission(&command)),
                    "capabilities/remote-webview.json must grant {} — injected scripts run on \
                     messenger.com and Tauri 2.11.1+ rejects remote IPC without it",
                    allow_permission(&command)
                );
            }
        }

        #[test]
        fn remote_capability_matches_messenger_and_facebook() {
            for expected in [
                "https://messenger.com",
                "https://www.messenger.com",
                "https://*.messenger.com",
                "https://facebook.com",
                "https://www.facebook.com",
                "https://*.facebook.com",
            ] {
                assert!(
                    REMOTE_CAPABILITY.contains(expected),
                    "remote-webview.json must keep {expected} in remote.urls"
                );
            }
        }

        #[test]
        fn remote_capability_does_not_grant_dom_snapshot() {
            assert!(
                !REMOTE_CAPABILITY.contains("\"allow-save-dom-snapshot\""),
                "remote pages must not be able to persist full-page HTML, which can contain \
                 private conversations"
            );
        }

        #[test]
        fn remote_capability_grants_scoped_opener_but_not_default() {
            assert!(
                REMOTE_CAPABILITY.contains("\"opener:allow-open-url\""),
                "the opener plugin's _blank/ctrl-click handler needs allow-open-url remotely"
            );
            assert!(
                REMOTE_CAPABILITY.contains("\"opener:allow-default-urls\""),
                "the opener URL scope must allow http(s)/mailto/tel"
            );
            assert!(
                !REMOTE_CAPABILITY.contains("\"opener:default\""),
                "opener:default also grants reveal-item-in-dir; use the scoped grants instead"
            );
        }
    }
}
