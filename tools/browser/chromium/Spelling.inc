R"JS(
((allowed, check) => {
    'use strict';
    // Keep the native control accessors and both callbacks inside this
    // closure. Only the focused control can request a spelling check.
    const call = fn => Function.prototype.call.bind(fn);
    const read = (type, key) => call(Object.getOwnPropertyDescriptor(type.prototype, key).get);
    const active = read(Document, 'activeElement'), attr = call(Element.prototype.getAttribute);
    const name = read(Element, 'localName'), type = read(HTMLInputElement, 'type');
    const enabled = read(HTMLElement, 'spellcheck');
    const edit = cls => ({
        value: read(cls, 'value'),
        range: call(cls.prototype.createValueRange), select: call(cls.prototype.setSelectionRange),
        cursor: read(cls, 'selectionEnd')
    });
    const input = edit(HTMLInputElement), area = edit(HTMLTextAreaElement);
    const focusNode = read(Selection, 'focusNode'), text = read(CharacterData, 'data');
    const selection = document.getSelection.bind(document);
    const point = document.caretPositionFromPoint.bind(document);
    const insert = document.execCommand.bind(document);
    const later = setTimeout.bind(window), cancel = clearTimeout.bind(window);
    const protectedFields = new WeakSet(), protect = call(WeakSet.prototype.add), protectedBefore = call(WeakSet.prototype.has);
    const slice = call(String.prototype.slice), parse = JSON.parse;
    const registry = CSS.highlights, markers = new Highlight();
    const add = call(Highlight.prototype.add), reset = call(Highlight.prototype.clear);
    const style = new CSSStyleSheet();
    style.replaceSync('::highlight(olo-spelling) { text-decoration: spelling-error; }');
    let pending, target, marked, timer;

    function control() {
        const field = active(document);
        if (!field || protectedBefore(protectedFields, field)) return null;
        const tag = name(field);
        const kind = tag === 'input' ? type(field) : tag === 'textarea' ? 'textarea' : field.isContentEditable ? 'editable' : '';
        if (!kind) return null;
        const hint = key => slice(attr(field, key) || '', 0, 121);
        const complete = hint('autocomplete');
        const hints = [hint('name'), hint('id'), hint('aria-label'), hint('placeholder'), hint('title')];
        const safe = allowed(kind === 'editable' ? 'text' : kind, complete, ...hints);
        if (safe === undefined) return null;
        for (let i = 0; i < 3 && field.labels?.[i]; ++i) {
            const nodes = field.labels[i].childNodes;
            for (let j = 0; j < 12 && nodes[j]; ++j) {
                if (nodes[j].nodeType === Node.TEXT_NODE) hints.push(slice(text(nodes[j]), 0, 160));
            }
        }
        if (!safe || !['text','search','textarea','editable'].includes(kind) ||
            !/^(?:on|off)?$/i.test(complete) || /user.?name|e-?mail|login|pass(word|phrase)|token|secret|code|credit|account|pin\b|card|payment|cv[cv]|authenticat|otp|verification/i.test(hints.join(' ')) ||
            (attr(field, 'inputmode') && !/^(text|search)$/i.test(attr(field, 'inputmode')))) {
            protect(protectedFields, field);
            return null;
        }
        if (!enabled(field)) return null;
        if (kind === 'editable') {
            const node = focusNode(selection());
            if (!node || node.nodeType !== Node.TEXT_NODE || !field.contains(node) || node.length > 32768) return null;
            return {field, node, value: text(node), cursor: selection().focusOffset};
        }
        const api = kind === 'textarea' ? area : input;
        if (field.readOnly || field.disabled) return null;
        const value = api.value(field);
        return value.length <= 32768 ? {field, node:field, api, value, cursor:api.cursor(field)} : null;
    }
    function current() {
        if (!pending) return false;
        const live = control();
        return live && live.field === pending.field && live.node === pending.node && live.value === pending.value;
    }
    function update() {
        timer = 0;
        const part = control();
        if (!part || !part.value || marked) return;
        // Bound the wire record even if JSON must escape every character.
        // Drop incomplete words at either end of a long paragraph.
        let first = Math.max(0, part.cursor - 4096);
        let last = Math.min(part.value.length, first + 8192);
        if (first) while (first < last && !/\s/.test(part.value[first - 1])) ++first;
        if (last < part.value.length) while (last > first && !/\s/.test(part.value[last])) --last;
        if (first >= last) return;
        const revision = check(slice(part.value, first, last));
        if (revision) pending = {...part, first, last, revision, errors:[]};
    }
    function changed(e) {
        const field = e.target;
        // As in Input.inc, Blink's compositionend can be untrusted.
        // Only resume a composition we saw start in this same control.
        if (e.type === 'compositionend') {
            if (field !== marked || field !== active(document)) return;
            marked = null;
        } else if (!e.isTrusted) return;
        if (field instanceof HTMLInputElement && type(field) === 'password') protect(protectedFields, field);
        // The native menu can temporarily take keyboard focus.
        if (e.type === 'focus' && current()) return;
        if (e.type === 'compositionstart') marked = field;
        if (e.type === 'focus') marked = null;
        if (timer) cancel(timer);
        pending = target = null;
        reset(markers);
        if (!marked) timer = later(update, 130);
    }
    for (const event of ['focus','input','compositionstart','compositionend'])
        document.addEventListener(event, changed, true);

    document.addEventListener('contextmenu', e => {
        target = null;
        if (!e.isTrusted || !current()) return;
        const caret = point(e.clientX, e.clientY);
        if (!caret || caret.offsetNode !== pending.node) return;
        for (const error of pending.errors) {
            if (error.start <= caret.offset && caret.offset <= error.end) {
                target = error;
                return;
            }
        }
    }, true);

    return function reply(revision, action, data) {
        if (!pending || revision !== pending.revision || !current()) return '';
        const {api, field, node, first, last, value} = pending;
        if (action === 'errors') {
            for (const {offset, length} of parse(data)) {
                const start = first + offset, end = start + length;
                if (start < first || start >= end || end > last) continue;
                let range;
                if (api) range = api.range(field, start, end);
                else {
                    range = document.createRange();
                    range.setStart(node, start);
                    range.setEnd(node, end);
                }
                add(markers, range);
                pending.errors.push({start, end});
            }
            if (!document.adoptedStyleSheets.includes(style)) document.adoptedStyleSheets.push(style);
            registry.set('olo-spelling', markers);
        } else if (target) {
            const {start, end} = target;
            if (action === 'word') return slice(value, start, end);
            if (action === 'replace' && data) {
                target = null;
                if (api) api.select(field, start, end);
                else selection().setBaseAndExtent(node, start, node, end);
                // Blink applies the edit, sends input and records it for Undo.
                if (current()) insert('insertText', false, data);
            }
        }
        return '';
    };
})
)JS"
