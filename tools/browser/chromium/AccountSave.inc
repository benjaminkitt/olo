R"JS(
function accountSave(emit, enabled) {
    const edited = new WeakMap();

    // Remember which controls the person edited or filled from Passwords.
    // Chromium collapses the range if a script replaces the password. The
    // range holds offsets, so no copy of the text survives between edits.
    function markFilled(input) {
        if (!(input instanceof HTMLInputElement)) return;
        edited.get(input)?.range?.disconnect();
        edited.delete(input);
        if (!enabled() || !input.form || !safeForm(input.form)) return;
        const field = fieldFor(input);
        if (!field || ![1, 2, 3, 5].includes(field.purpose)) return;
        let range;
        if (field.purpose === 2 || field.purpose === 3) {
            if (input.type !== 'password') return;
            try {
                range = input.createValueRange(0, 1);
            } catch {
                // An empty field has no first character.
                return;
            }
        }
        edited.set(input, {form:input.form, key:field.key, purpose:field.purpose, range});
    }
    addEventListener('input', event => {
        if (event.isTrusted && event.target === document.activeElement) markFilled(event.target);
    }, true);

    // A page can call click() or requestSubmit() during a real key press.
    // Chromium identifies the gesture that actually initiated the navigation.
    navigation.addEventListener('navigate', event => {
        if (!enabled() || self !== top || !isSecureContext || document.visibilityState !== 'visible' ||
            !document.hasFocus() || !navigator.userActivation.isActive || !event.isTrusted ||
            !event.userInitiated || !event.formData || event.defaultPrevented || event.signal.aborted ||
            event.destination.sameDocument) return;
        const target = new URL(event.destination.url);
        if (target.origin !== location.origin || target.username || target.password) return;
        const source = event.sourceElement;
        const form = source instanceof HTMLFormElement ? source : source?.form;
        if (!form) return;
        const scope = accountForm(form, true);
        if (!scope) return;
        const method = source !== form && source.hasAttribute('formmethod')
            ? source.formMethod : Object.getOwnPropertyDescriptor(HTMLFormElement.prototype, 'method').get.call(form);
        if (method !== 'post') return;

        let username = '', current = '', replacement = '';
        for (const input of scope.controls) {
            const mark = edited.get(input);
            if (!mark || mark.form !== form || input.form !== form) continue;
            const field = fieldFor(input);
            if (!field || mark.purpose !== field.purpose || mark.key !== field.key ||
                !input.name || !visibleField(input)) continue;
            if (mark.range?.collapsed) return;
            const value = event.formData.get(input.name);
            if (!value) continue;
            if (typeof value !== 'string' || value !== input.value) return;
            if (field.purpose === 1 || field.purpose === 5) {
                if (!username || field.purpose === 1) username = value;
            } else if (field.purpose === 3) {
                if (replacement && replacement !== value) return;
                replacement = value;
            } else {
                if (current && current !== value) return;
                current = value;
            }
        }
        const password = replacement || current;
        if (password && password.length <= 4096 && username.length <= 512)
            emit({type:'view_offer_login', origin:location.origin, username, password});
    });
    return markFilled;
}
)JS"
