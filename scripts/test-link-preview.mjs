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

function matchesSingle(el, selector) {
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
    // and the refetch fails.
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
    assert.ok(env.state.fetched.length >= 2, 'expired cache should trigger a refetch attempt');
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

const scenarios = [
    ['authoritative setting sync', scenarioAuthoritativeSettingSync],
    ['card domain + click routing', scenarioCardDomainAndClickRouting],
    ['stale card removal', scenarioStaleCardRemovedOnUrlEdit],
    ['hidden fallback restore after failed refetch', scenarioHiddenFallbackRestoredAfterFailedRefetch],
    ['disable restores + stops fetching', scenarioDisableRestoresAndStopsFetching],
    ['timeout failure cleared on enable', scenarioTimeoutFailureClearsOnEnable],
    ['disabled rejection pauses without loop', scenarioDisabledRejectionPausesWithoutLoop],
    ['observer in-place upgrade + href change', scenarioObserverInPlaceUpgradeAndHrefChange],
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
