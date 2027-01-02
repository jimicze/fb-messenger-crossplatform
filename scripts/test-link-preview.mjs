// Behavioral fake-DOM/timer harness for the injected link preview script.
// Run with: node scripts/test-link-preview.mjs
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const libSource = fs.readFileSync(path.join(root, 'src-tauri/src/lib.rs'), 'utf8');

function extractScript(name) {
    const prefix = `const ${name}: &str = r#"`;
    const start = libSource.indexOf(prefix);
    assert.notEqual(start, -1, `missing ${name}`);
    const bodyStart = start + prefix.length;
    const bodyEnd = libSource.indexOf('"#;', bodyStart);
    assert.notEqual(bodyEnd, -1, `unterminated ${name}`);
    return libSource.slice(bodyStart, bodyEnd);
}

const LINK_SCRIPT = extractScript('LINK_PREVIEW_SCRIPT');
const WINDOW_SCRIPT = extractScript('WINDOW_OPEN_OVERRIDE_SCRIPT');
const SNAPSHOT_SCRIPT = extractScript('SNAPSHOT_TRIGGER_SCRIPT');

function matchesSingle(el, selector) {
    if (selector.startsWith('#')) {
        return el.getAttribute('id') === selector.slice(1);
    }
    const tagMatch = selector.match(/^([a-zA-Z][a-zA-Z0-9-]*)/);
    if (tagMatch && el.tagName !== tagMatch[1].toUpperCase()) return false;
    let rest = selector.slice(tagMatch ? tagMatch[0].length : 0);
    if (!rest) return true;
    const attrRe = /\[([^\]]+)\]/g;
    let consumed = 0;
    let m;
    while ((m = attrRe.exec(rest))) {
        if (m.index !== consumed) return false;
        consumed = attrRe.lastIndex;
        const inner = m[1];
        const eq = inner.indexOf('=');
        let name = inner;
        let value;
        if (eq >= 0) {
            name = inner.slice(0, eq).trim();
            value = inner.slice(eq + 1).trim();
            if (
                (value.startsWith('"') && value.endsWith('"')) ||
                (value.startsWith("'") && value.endsWith("'"))
            ) {
                value = value.slice(1, -1);
            }
        }
        if (!el.attrs.has(name)) return false;
        if (value !== undefined && el.attrs.get(name) !== value) return false;
    }
    return consumed === rest.length;
}

function matchesSelector(el, selector) {
    return selector.split(',').some((part) => matchesSingle(el, part.trim()));
}

class FakeElement {
    constructor(tag, doc) {
        this.tagName = String(tag).toUpperCase();
        this.nodeType = 1;
        this.doc = doc;
        this.attrs = new Map();
        this.children = [];
        this.parentElement = null;
        this.style = {};
        this.listeners = {};
        this._text = '';
    }
    get isConnected() {
        let p = this;
        while (p) {
            if (p === this.doc.documentElement) return true;
            p = p.parentElement;
        }
        return false;
    }
    get id() {
        return this.getAttribute('id') || '';
    }
    set id(v) {
        this.setAttribute('id', v);
    }
    get className() {
        return this.getAttribute('class') || '';
    }
    set className(v) {
        this.setAttribute('class', v);
    }
    get href() {
        return this.getAttribute('href') || '';
    }
    set href(v) {
        this.setAttribute('href', v);
    }
    get textContent() {
        if (this.children.length === 0) return this._text;
        return this.children.map((c) => c.textContent).join('');
    }
    set textContent(v) {
        this.children = [];
        this._text = String(v);
    }
    setAttribute(name, value) {
        this.attrs.set(String(name).toLowerCase(), String(value));
    }
    getAttribute(name) {
        const key = String(name).toLowerCase();
        return this.attrs.has(key) ? this.attrs.get(key) : null;
    }
    removeAttribute(name) {
        this.attrs.delete(String(name).toLowerCase());
    }
    appendChild(child) {
        if (child.parentElement) child.parentElement.removeChild(child);
        child.parentElement = this;
        this.children.push(child);
        return child;
    }
    cloneNode(deep) {
        const clone = new FakeElement(this.tagName.toLowerCase(), this.doc);
        for (const [key, value] of this.attrs) clone.attrs.set(key, value);
        clone.style = { ...this.style };
        clone._text = this._text;
        if (deep) {
            for (const child of this.children) clone.appendChild(child.cloneNode(true));
        }
        return clone;
    }
    get outerHTML() {
        const tag = this.tagName.toLowerCase();
        let attrs = '';
        for (const [key, value] of this.attrs) {
            attrs += ` ${key}="${String(value).replace(/"/g, '&quot;')}"`;
        }
        const inner = this.children.length
            ? this.children.map((child) => child.outerHTML).join('')
            : this._text;
        return `<${tag}${attrs}>${inner}</${tag}>`;
    }
    insertBefore(child, ref) {
        if (child.parentElement) child.parentElement.removeChild(child);
        child.parentElement = this;
        const idx = ref ? this.children.indexOf(ref) : -1;
        if (idx === -1) this.children.push(child);
        else this.children.splice(idx, 0, child);
        return child;
    }
    removeChild(child) {
        const idx = this.children.indexOf(child);
        if (idx >= 0) this.children.splice(idx, 1);
        child.parentElement = null;
        return child;
    }
    addEventListener(type, fn) {
        (this.listeners[type] ||= []).push(fn);
    }
    dispatchEvent(ev) {
        ev.target = ev.target || this;
        ev.defaultPrevented = false;
        ev.propagationStopped = false;
        ev.preventDefault = () => {
            ev.defaultPrevented = true;
        };
        ev.stopPropagation = () => {
            ev.propagationStopped = true;
        };
        for (const fn of this.listeners[ev.type] || []) {
            fn.call(this, ev);
        }
        return !ev.defaultPrevented;
    }
    matches(selector) {
        return matchesSelector(this, selector);
    }
    closest(selector) {
        let el = this;
        while (el) {
            if (matchesSelector(el, selector)) return el;
            el = el.parentElement;
        }
        return null;
    }
    querySelectorAll(selector) {
        const out = [];
        const walk = (el) => {
            for (const child of el.children) {
                if (matchesSelector(child, selector)) out.push(child);
                walk(child);
            }
        };
        walk(this);
        return out;
    }
    querySelector(selector) {
        return this.querySelectorAll(selector)[0] || null;
    }
}

class FakeDocument {
    constructor() {
        this.documentElement = new FakeElement('html', this);
        this.head = new FakeElement('head', this);
        this.body = new FakeElement('body', this);
        this.documentElement.appendChild(this.head);
        this.documentElement.appendChild(this.body);
        this.readyState = 'complete';
        this.listeners = {};
    }
    createElement(tag) {
        return new FakeElement(tag, this);
    }
    querySelectorAll(selector) {
        return this.documentElement.querySelectorAll(selector);
    }
    querySelector(selector) {
        return this.documentElement.querySelector(selector);
    }
    getElementById(id) {
        const out = this.documentElement.querySelectorAll(`[id="${id}"]`);
        return out[0] || null;
    }
    addEventListener(type, fn) {
        (this.listeners[type] ||= []).push(fn);
    }
}

function createEnv({ initialEnabled = true, enabledSetting = true } = {}) {
    const document = new FakeDocument();
    const clock = { now: 1_000_000 };
    const timers = new Map();
    let timerId = 1;
    const observers = [];
    const state = {
        enabledSetting,
        fetched: [],
        opened: [],
        navigated: [],
        logs: [],
        snapshots: [],
        fetchHandler: () => Promise.resolve(null),
    };

    const invoke = (cmd, args) => {
        if (cmd === 'js_log') {
            state.logs.push(args && args.message);
            return Promise.resolve();
        }
        if (cmd === 'get_link_previews_enabled') {
            return Promise.resolve(state.enabledSetting);
        }
        if (cmd === 'fetch_link_preview') {
            const url = args && args.url;
            state.fetched.push(url);
            try {
                return Promise.resolve(state.fetchHandler(url));
            } catch (err) {
                return Promise.reject(err);
            }
        }
        if (cmd === 'open_external') {
            state.opened.push(args && args.url);
            return Promise.resolve();
        }
        if (cmd === 'save_snapshot') {
            state.snapshots.push(args || {});
            return Promise.resolve();
        }
        return Promise.resolve();
    };

    const windowObj = {
        __TAURI__: { core: { invoke } },
        location: {
            href: 'https://www.messenger.com/e2ee/t/1',
            assign(url) {
                state.navigated.push(url);
            },
        },
        addEventListener() {},
        open() {
            return null;
        },
    };
    windowObj.window = windowObj;

    class FakeMutationObserver {
        constructor(cb) {
            this.cb = cb;
            observers.push(this);
        }
        observe() {}
        disconnect() {}
    }

    const setTimeoutFake = (fn, ms) => {
        const id = timerId++;
        timers.set(id, { fn, due: clock.now + Math.max(0, Number(ms) || 0) });
        return id;
    };
    const clearTimeoutFake = (id) => timers.delete(id);

    const context = vm.createContext({
        window: windowObj,
        document,
        location: windowObj.location,
        console,
        URL,
        Map,
        Set,
        WeakMap,
        Promise,
        Date: { now: () => clock.now },
        setTimeout: setTimeoutFake,
        clearTimeout: clearTimeoutFake,
        getComputedStyle: () => ({
            backgroundColor: 'rgba(0, 0, 0, 0)',
            borderTopLeftRadius: '0px',
        }),
        MutationObserver: FakeMutationObserver,
        navigator: { onLine: true },
        sessionStorage: {
            getItem() {
                throw new Error('sessionStorage must not be used for preview setting');
            },
            setItem() {
                throw new Error('sessionStorage must not be used for preview setting');
            },
        },
    });

    const flush = async () => {
        for (let i = 0; i < 20; i++) await Promise.resolve();
    };

    const advance = async (ms) => {
        const target = clock.now + ms;
        let iterations = 0;
        for (;;) {
            await flush();
            let next = null;
            for (const [id, timer] of timers) {
                if (timer.due <= target) {
                    if (
                        !next ||
                        timer.due < next.timer.due ||
                        (timer.due === next.timer.due && id < next.id)
                    ) {
                        next = { id, timer };
                    }
                }
            }
            if (!next) break;
            timers.delete(next.id);
            clock.now = Math.max(clock.now, next.timer.due);
            next.timer.fn();
            if (++iterations > 2000) throw new Error('timer loop detected');
        }
        clock.now = target;
        await flush();
    };

    const notifyMutations = (mutations) => {
        for (const observer of observers) observer.cb(mutations);
    };

    const load = async () => {
        windowObj.__mxLinkPreviewsInitialEnabled = initialEnabled;
        vm.runInContext(WINDOW_SCRIPT, context, { filename: 'window-open.js' });
        vm.runInContext(LINK_SCRIPT, context, { filename: 'link-preview.js' });
        await flush();
    };

    const addArticle = () => {
        const article = document.createElement('div');
        article.setAttribute('role', 'article');
        document.body.appendChild(article);
        return article;
    };

    const addPlainLink = (article, href, text) => {
        const anchor = document.createElement('a');
        anchor.setAttribute('href', href);
        const span = document.createElement('span');
        span.textContent = text || href;
        anchor.appendChild(span);
        article.appendChild(anchor);
        return anchor;
    };

    const addAttachment = (article, href, label, text) => {
        const anchor = document.createElement('a');
        anchor.setAttribute('href', href);
        anchor.setAttribute('aria-label', label);
        const span = document.createElement('span');
        span.textContent = text || new URL(href).hostname;
        anchor.appendChild(span);
        article.appendChild(anchor);
        return anchor;
    };

    return {
        clock,
        context,
        document,
        state,
        window: windowObj,
        load,
        advance,
        flush,
        notifyMutations,
        addArticle,
        addPlainLink,
        addAttachment,
        createElement: (tag) => document.createElement(tag),
    };
}

function findByClass(rootEl, className) {
    const out = [];
    const walk = (el) => {
        for (const child of el.children) {
            if (child.className.split(/\s+/).includes(className)) out.push(child);
            walk(child);
        }
    };
    walk(rootEl);
    return out;
}

const previewFor = (url, extra = {}) => ({
    url,
    title: `Title ${new URL(url).hostname}`,
    description: 'Description',
    siteName: 'Example Site',
    imageDataUrl: '',
    provider: 'opengraph',
    ...extra,
});

async function scenarioAuthoritativeSettingSync() {
    const env = createEnv({ initialEnabled: true, enabledSetting: false });
    const article = env.addArticle();
    env.addPlainLink(article, 'https://example.com/a');
    env.state.fetchHandler = (url) => previewFor(url);
    await env.load();
    await env.advance(2000);
    assert.equal(env.state.fetched.length, 0, 'disabled Rust setting must block fetch despite startup true');
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 0);

    // Live enable (saved setting + menu eval) should fetch and inject.
    env.state.enabledSetting = true;
    env.window.__mxSetLinkPreviewsEnabled(true);
    await env.advance(2000);
    assert.deepEqual(env.state.fetched, ['https://example.com/a']);
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 1);
}

async function scenarioCardDomainAndClickRouting() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    const article = env.addArticle();
    const url = 'https://docs.google.com/document/d/abc';
    env.addPlainLink(article, url);
    env.state.fetchHandler = (u) => previewFor(u, { siteName: 'www.google.com' });
    await env.load();
    await env.advance(2000);

    const cards = article.querySelectorAll('[data-mx-link-preview]');
    assert.equal(cards.length, 1);
    const card = cards[0];
    const domains = findByClass(card, 'mx-link-preview__domain');
    assert.equal(domains.length, 1);
    assert.equal(
        domains[0].textContent,
        'docs.google.com · google.com',
        'real hostname must come first and normalized www. siteName appended only as secondary'
    );

    const click = { type: 'click' };
    card.dispatchEvent(click);
    assert.equal(click.defaultPrevented, true);
    assert.deepEqual(env.state.opened, [url], 'card click must route through open_external');
}

async function scenarioStaleCardRemovedOnUrlEdit() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    const article = env.addArticle();
    const urlA = 'https://example.com/a';
    const urlB = 'https://example.com/b';
    const oldAnchor = env.addPlainLink(article, urlA);
    env.state.fetchHandler = (url) => previewFor(url);
    await env.load();
    await env.advance(2000);
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 1);
    assert.equal(
        article.querySelector('[data-mx-link-preview]').getAttribute('data-mx-link-preview'),
        urlA
    );

    article.removeChild(oldAnchor);
    env.addPlainLink(article, urlB);
    env.notifyMutations([{ type: 'childList', addedNodes: [article.children[0]], removedNodes: [oldAnchor] }]);
    await env.advance(2500);

    const cards = article.querySelectorAll('[data-mx-link-preview]');
    assert.equal(cards.length, 1, 'old card must be removed and new card injected');
    assert.equal(cards[0].getAttribute('data-mx-link-preview'), urlB);
}

async function scenarioHiddenFallbackRestoredAfterFailedRefetch() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    const article = env.addArticle();
    const url = 'https://www.youtube.com/watch?v=abc';
    const anchor = env.addAttachment(
        article,
        url,
        'Otevřít přílohu, www.youtube.com',
        'www.youtube.com'
    );
    env.state.fetchHandler = (u) => previewFor(u);
    await env.load();
    await env.advance(2000);
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 1);
    assert.equal(anchor.getAttribute('data-mx-lp-hidden'), '1');
    assert.equal(anchor.style.display, 'none');

    // Let the loaded cache entry expire, then React removes the injected card
    // and any refetch would fail; the hidden fallback must still be restored.
    await env.advance(31 * 60 * 1000);
    const card = article.querySelector('[data-mx-link-preview]');
    card.parentElement.removeChild(card);
    anchor.setAttribute('aria-label', 'non-attachment label changed later');
    env.state.fetchHandler = () => Promise.reject(new Error('network down'));
    env.notifyMutations([{ type: 'childList', addedNodes: [], removedNodes: [card] }]);
    await env.advance(2000);

    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 0);
    assert.equal(anchor.getAttribute('data-mx-lp-hidden'), null, 'hidden marker must be removed');
    assert.equal(anchor.style.display, '', 'fallback anchor must be visible again');
}

async function scenarioDisableRestoresAndStopsFetching() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    const article = env.addArticle();
    const url = 'https://www.youtube.com/watch?v=def';
    const anchor = env.addAttachment(
        article,
        url,
        'Otevřít přílohu, www.youtube.com',
        'www.youtube.com'
    );
    env.state.fetchHandler = (u) => previewFor(u);
    await env.load();
    await env.advance(2000);
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 1);
    assert.equal(anchor.getAttribute('data-mx-lp-hidden'), '1');

    env.window.__mxSetLinkPreviewsEnabled(false);
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 0);
    assert.equal(anchor.getAttribute('data-mx-lp-hidden'), null);
    assert.equal(anchor.style.display, '');

    const fetchesBefore = env.state.fetched.length;
    env.notifyMutations([{ type: 'childList', addedNodes: [anchor], removedNodes: [] }]);
    await env.advance(2000);
    assert.equal(env.state.fetched.length, fetchesBefore, 'disabled script must not fetch');
}

async function scenarioTimeoutFailureClearsOnEnable() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    const article = env.addArticle();
    const url = 'https://example.com/timeout';
    env.addPlainLink(article, url);
    let calls = 0;
    env.state.fetchHandler = () => {
        calls += 1;
        if (calls === 1) return Promise.reject(new Error('request failed: timeout'));
        return Promise.resolve(previewFor(url));
    };
    await env.load();
    await env.advance(2000);
    assert.equal(env.state.fetched.length, 1);
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 0);

    env.window.__mxSetLinkPreviewsEnabled(false);
    env.window.__mxSetLinkPreviewsEnabled(true);
    await env.advance(2000);
    assert.equal(env.state.fetched.length, 2, 're-enabling must clear failed cache and retry');
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 1);
}

async function scenarioDisabledRejectionPausesWithoutLoop() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    const article = env.addArticle();
    const url = 'https://example.com/disabled-race';
    env.addPlainLink(article, url);
    let calls = 0;
    env.state.fetchHandler = () => {
        calls += 1;
        if (calls === 1) return Promise.reject(new Error('link previews disabled'));
        return Promise.resolve(previewFor(url));
    };
    await env.load();
    await env.advance(2000);
    assert.equal(env.state.fetched.length, 1, 'disabled rejection must not retry in a loop');
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 0);

    env.state.enabledSetting = true;
    env.window.__mxSetLinkPreviewsEnabled(true);
    await env.advance(2000);
    assert.equal(env.state.fetched.length, 2);
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 1);
}

async function scenarioObserverInPlaceUpgradeAndHrefChange() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    const article = env.addArticle();
    const url = 'https://www.youtube.com/watch?v=ghi';
    const anchor = env.addAttachment(
        article,
        url,
        'Otevřít přílohu, www.youtube.com',
        'www.youtube.com'
    );
    env.state.fetchHandler = (u) => previewFor(u);
    await env.load();
    await env.advance(2000);
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 1);
    assert.equal(anchor.getAttribute('data-mx-lp-hidden'), '1');

    // In-place native rich preview (image added): card removed, anchor revealed.
    const img = env.createElement('img');
    anchor.appendChild(img);
    env.notifyMutations([{ type: 'childList', addedNodes: [img], removedNodes: [] }]);
    await env.advance(2000);
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 0);
    assert.equal(anchor.getAttribute('data-mx-lp-hidden'), null);
    assert.equal(anchor.style.display, '');

    // href mutation on a plain link triggers reconciliation to the new URL.
    const plain = env.addPlainLink(article, 'https://example.com/old');
    env.notifyMutations([{ type: 'childList', addedNodes: [plain], removedNodes: [] }]);
    await env.advance(2500);
    assert.equal(
        article.querySelector('[data-mx-link-preview]').getAttribute('data-mx-link-preview'),
        'https://example.com/old'
    );
    plain.setAttribute('href', 'https://example.com/new');
    env.notifyMutations([{ type: 'attributes', attributeName: 'href', target: plain }]);
    await env.advance(2500);
    const cards = article.querySelectorAll('[data-mx-link-preview]');
    assert.equal(cards.length, 1);
    assert.equal(cards[0].getAttribute('data-mx-link-preview'), 'https://example.com/new');
}

async function scenarioInvalidHiddenAttachmentsRestored() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    const article1 = env.addArticle();
    const a1 = env.addAttachment(
        article1,
        'https://www.youtube.com/watch?v=label',
        'Otevřít přílohu, www.youtube.com',
        'www.youtube.com'
    );
    const article2 = env.addArticle();
    const a2 = env.addAttachment(
        article2,
        'https://www.youtube.com/watch?v=href',
        'Otevřít přílohu, www.youtube.com',
        'www.youtube.com'
    );
    env.state.fetchHandler = (url) => previewFor(url);
    await env.load();
    await env.advance(2000);
    assert.equal(article1.querySelectorAll('[data-mx-link-preview]').length, 1);
    assert.equal(article2.querySelectorAll('[data-mx-link-preview]').length, 1);
    assert.equal(a1.getAttribute('data-mx-lp-hidden'), '1');
    assert.equal(a2.getAttribute('data-mx-lp-hidden'), '1');

    // Label no longer qualifies for enrichment.
    a1.removeAttribute('aria-label');
    env.notifyMutations([{ type: 'attributes', attributeName: 'aria-label', target: a1 }]);
    // URL now points to an excluded/internal host, so it is no candidate.
    a2.setAttribute('href', 'https://www.facebook.com/profile');
    env.notifyMutations([{ type: 'attributes', attributeName: 'href', target: a2 }]);
    await env.advance(2000);

    assert.equal(a1.getAttribute('data-mx-lp-hidden'), null);
    assert.equal(a1.style.display, '');
    assert.equal(a2.getAttribute('data-mx-lp-hidden'), null);
    assert.equal(a2.style.display, '');
    assert.equal(article2.querySelectorAll('[data-mx-link-preview]').length, 0);
}

async function scenarioPerMessageAttemptCapIncludesFailures() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    const article = env.addArticle();
    for (let i = 0; i < 5; i++) {
        env.addPlainLink(article, `https://example.com/f${i}`);
    }
    env.state.fetchHandler = () => Promise.reject(new Error('http status 404'));
    await env.load();
    await env.advance(3000);
    assert.equal(env.state.fetched.length, 3, 'at most 3 distinct URLs attempted per message');
    assert.equal(new Set(env.state.fetched).size, 3);
    await env.advance(10 * 60 * 1000);
    assert.equal(env.state.fetched.length, 3, 'failures must still count against per-message cap');
}

async function scenarioEvictedFailuresRespectCooldown() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    for (let i = 0; i < 205; i++) {
        const article = env.addArticle();
        env.addPlainLink(article, `https://fail.example.com/${i}`);
    }
    env.state.fetchHandler = () => Promise.reject(new Error('http status 404'));
    await env.load();
    await env.advance(5000);
    assert.equal(env.state.fetched.length, 205);
    assert.equal(new Set(env.state.fetched).size, 205);
    await env.advance(60000);
    assert.equal(
        env.state.fetched.length,
        205,
        'failure deadlines outside evictable cache must prevent refetch loops'
    );
}

async function scenarioResolvedPreviewsInjectBeforeCacheEviction() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    for (let i = 0; i < 205; i++) {
        const article = env.addArticle();
        env.addPlainLink(article, `https://ok.example.com/${i}`);
    }
    env.state.fetchHandler = (url) => previewFor(url);
    await env.load();
    await env.advance(5000);
    assert.equal(env.state.fetched.length, 205);
    assert.equal(
        env.document.querySelectorAll('[data-mx-link-preview]').length,
        205,
        'resolved previews must inject immediately even if the bounded cache evicts entries'
    );
}

async function scenarioSnapshotCloneStripsPreviewArtifacts() {
    const env = createEnv({ initialEnabled: true, enabledSetting: true });
    const article = env.addArticle();
    const anchor = env.addAttachment(
        article,
        'https://www.youtube.com/watch?v=snap',
        'Otevřít přílohu, www.youtube.com',
        'www.youtube.com'
    );
    env.state.fetchHandler = (url) =>
        previewFor(url, { imageDataUrl: 'data:image/png;base64,AAAA' });
    await env.load();
    await env.advance(2000);
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 1);
    assert.equal(anchor.getAttribute('data-mx-lp-hidden'), '1');

    vm.runInContext(SNAPSHOT_SCRIPT, env.context);
    await env.flush();
    assert.equal(env.state.snapshots.length, 1);
    const html = env.state.snapshots[0].html;
    assert.ok(!html.includes('data-mx-link-preview'));
    assert.ok(!html.includes('data-mx-lp-hidden'));
    assert.ok(!html.includes('mx-link-preview-style'));
    assert.ok(!html.includes('data:image/png;base64,AAAA'));
    assert.ok(html.includes('youtube.com'));
    // The live DOM must remain untouched by the cleanup clone.
    assert.equal(article.querySelectorAll('[data-mx-link-preview]').length, 1);
    assert.equal(anchor.getAttribute('data-mx-lp-hidden'), '1');
}

const scenarios = [
    ['authoritative setting sync', scenarioAuthoritativeSettingSync],
    ['card domain + click routing', scenarioCardDomainAndClickRouting],
    ['stale card removal', scenarioStaleCardRemovedOnUrlEdit],
    ['hidden fallback restore after card removal', scenarioHiddenFallbackRestoredAfterFailedRefetch],
    ['disables restore + stops fetching', scenarioDisableRestoresAndStopsFetching],
    ['timeout failure cleared on enable', scenarioTimeoutFailureClearsOnEnable],
    ['disabled rejection pauses without loop', scenarioDisabledRejectionPausesWithoutLoop],
    ['observer in-place upgrade + href change', scenarioObserverInPlaceUpgradeAndHrefChange],
    ['invalid hidden attachments restored', scenarioInvalidHiddenAttachmentsRestored],
    ['per-message attempt cap includes failures', scenarioPerMessageAttemptCapIncludesFailures],
    ['evicted failures respect cooldown', scenarioEvictedFailuresRespectCooldown],
    ['resolved previews inject before eviction', scenarioResolvedPreviewsInjectBeforeCacheEviction],
    ['snapshot clone strips preview artifacts', scenarioSnapshotCloneStripsPreviewArtifacts],
];

let failed = 0;
for (const [name, fn] of scenarios) {
    try {
        await fn();
        console.log(`PASS ${name}`);
    } catch (err) {
        failed += 1;
        console.error(`FAIL ${name}`);
        console.error(err);
    }
}
if (failed > 0) process.exit(1);
console.log(`All ${scenarios.length} link preview scenarios passed.`);
