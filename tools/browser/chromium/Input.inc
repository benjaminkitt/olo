R"JS(
((allowed, publish) => {
    'use strict';
    // Capture the control accessors before the page installs its own. Neither
    // callback is a property of window or of a page element.
    const call = fn => Function.prototype.call.bind(fn);
    const getter = (type, key) => call(Object.getOwnPropertyDescriptor(type.prototype, key).get);
    const active = getter(Document, 'activeElement');
    const localName = getter(Element, 'localName');
    const attribute = call(Element.prototype.getAttribute);
    const inputType = getter(HTMLInputElement, 'type');
    const read = type => ({
        start: getter(type, 'selectionStart'),
        end: getter(type, 'selectionEnd'),
        direction: getter(type, 'selectionDirection'),
        value: getter(type, 'value'),
    });
    const input = read(HTMLInputElement), area = read(HTMLTextAreaElement);
    const slice = call(String.prototype.slice), unit = call(String.prototype.charCodeAt);
    const min = Math.min, max = Math.max;
    const protectedFields = new WeakSet();
    const known = call(WeakSet.prototype.has), protect = call(WeakSet.prototype.add);
    const schedule = window.queueMicrotask.bind(window);
    const doc = document;
    let marked = null;

    function report() {
        const field = active(doc);
        if (!field || field === marked) return;
        const control = localName(field) === 'textarea' ? area : localName(field) === 'input' ? input : null;
        if (!control) return;
        const type = control === input ? inputType(field) : 'textarea';
        const hint = key => slice(attribute(field, key) || '', 0, 121);
        const safe = !known(protectedFields, field) && allowed(type, hint('autocomplete'), hint('name'),
            hint('id'), hint('aria-label'), hint('placeholder'), hint('title'));
        // The frame can still be gaining focus. Leave it to the next event.
        if (safe === undefined) return;
        if (!safe) {
            protect(protectedFields, field);
            publish();
            return;
        }
        const start = control.start(field), end = control.end(field);
        if (start === null || end === null) return;
        const backward = control.direction(field) === 'backward';
        const cursor = backward ? start : end;
        const value = control.value(field);
        const splits = n => unit(value, n-1) >= 0xd800 && unit(value, n-1) <= 0xdbff &&
            unit(value, n) >= 0xdc00 && unit(value, n) <= 0xdfff;
        if (splits(start) || splits(end)) return;
        let left = max(0, cursor - 1024), right = min(value.length, cursor + 1024);
        if (splits(left)) ++left;
        if (splits(right)) --right;
        publish(slice(value, left, cursor), slice(value, cursor, right), cursor, backward ? end : start,
            end - start <= 16000 ? slice(value, start, end) : '');
    }

    // Blink includes the marked text in .value. Keep the last committed
    // context until compositionend, even when the caret moves meanwhile.
    function changed(event) {
        // Blink sends compositionend with isTrusted false. Use it only to
        // re-read the field whose native composition started here. Never
        // forward event.data. The next preedit may start in the same turn.
        if (event.type === 'compositionend') {
            if (marked && marked === event.target && marked === active(doc)) {
                marked = null;
                report();
            }
            return;
        }
        if (!event.isTrusted) return;
        if (event.type === 'compositionstart') {
            marked = active(doc);
            return;
        }
        if (event.type === 'blur') marked = null;
        else schedule(report);
    }
    for (const name of ['focus', 'blur', 'input', 'selectionchange', 'compositionstart', 'compositionend'])
        addEventListener(name, changed, true);
})
)JS"
