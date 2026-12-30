R"JS(
// AccountFields and AccountSave run together in the main frame's isolated
// world. A form can have controls named "action" or "elements". Read the
// form's native properties even in that case.
function accountForm(form, withControls) {
    if (self !== top || !isSecureContext || self.origin !== location.origin ||
        !(location.protocol === 'https:' || (location.protocol === 'http:' &&
            ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname)))) return null;
    if (!form) return {action: '', controls: null};
    if (!(form instanceof HTMLFormElement) || Node.prototype.getRootNode.call(form) !== document) return null;
    const actions = [];
    function allow(element, prefix) {
        const attr = name => Element.prototype.getAttribute.call(element, prefix + name) || '';
        const raw = attr('action');
        if (raw.length > 4096) return false;
        const url = URL.parse(raw || location.href, document.baseURI);
        if (!url || url.origin !== location.origin || url.protocol !== location.protocol || url.username || url.password) return false;
        const values = [raw, url.href, attr('method'), attr('target'), attr('enctype')];
        if (actions.length >= 64 || values.some(s => s.length > 4096)) return false;
        actions.push(values);
        return true;
    }
    if (!allow(form, '')) return null;
    if (!withControls) return {};
    const controls = Object.getOwnPropertyDescriptor(HTMLFormElement.prototype, 'elements').get.call(form);
    if (controls.length > 2048) return null;
    for (const control of controls) {
        if (control.hasAttribute('formaction') && !allow(control, 'form')) return null;
    }
    // Image submit buttons don't appear in form.elements.
    for (const image of document.querySelectorAll('input[type=image][formaction]')) {
        if (image.form === form && !allow(image, 'form')) return null;
    }
    return {action: JSON.stringify(actions), controls};
}

function safeForm(form) {
    return accountForm(form) !== null;
}

function visibleField(element) {
    if (!element.isConnected || element.getRootNode() !== document ||
        element.closest('[hidden],[inert],[aria-hidden=true],[aria-disabled=true]') ||
        !element.checkVisibility({opacityProperty: true, visibilityProperty: true})) return false;
    const r = element.getBoundingClientRect();
    const x = r.left + r.width / 2, y = r.top + r.height / 2;
    return r.width >= 1 && r.height >= 1 && x >= 0 && x < innerWidth && y >= 0 && y < innerHeight &&
        element.contains(document.elementFromPoint(x, y));
}

function cardRole(autocomplete, label) {
    const roles = {
        'cc-number': 'number', 'cc-csc': 'csc', 'cc-exp': 'expiry', 'cc-exp-month': 'month',
        'cc-exp-year': 'year', 'cc-name': 'name', 'cc-given-name': 'given',
        'cc-family-name': 'family', 'cc-type': 'brand'
    };
    for (const part of autocomplete.split(/\s+/)) {
        if (Object.hasOwn(roles, part)) return roles[part];
        if (part && !part.startsWith('section-') && !['billing', 'shipping', 'on', 'off'].includes(part)) return '';
    }
    if (/cvv|cvc|csc|card security|card verification/.test(label)) return 'csc';
    if (/card ?holder|name ?on ?card|cc-name/.test(label)) return 'name';
    if (/expir|cc-exp|exp(month|year|[_-])|mm\/yy/.test(label))
        return label.includes('month') ? 'month' : label.includes('year') ? 'year' : 'expiry';
    if (/card[ _-]?number|cc-number|ccnum/.test(label)) return 'number';
    return '';
}

function fieldFor(element) {
    const select = element instanceof HTMLSelectElement;
    if ((!select && !(element instanceof HTMLInputElement)) || !element.isConnected ||
        element.matches(':disabled') || element.readOnly || element.multiple) return null;
    const type = element.type;
    if (!select && !['text', 'email', 'password', 'tel', 'number', 'month'].includes(type)) return null;
    const attrs = ['name', 'id', 'autocomplete', 'aria-label', 'placeholder'].map(k => element.getAttribute(k) || '');
    if (attrs.some(s => s.length > 120 || !s.isWellFormed())) return null;
    const [name, id, complete, aria, placeholder] = attrs;
    const autocomplete = complete.toLowerCase();
    const labels = [name, id, aria, placeholder];
    for (let i = 0; i < 3 && element.labels?.[i]; ++i) {
        const label = element.labels[i];
        for (let j = 0; j < 12 && label.childNodes[j]; ++j) {
            const text = label.childNodes[j];
            if (text.nodeType === Node.TEXT_NODE && text.length <= 160) labels.push(text.data);
        }
    }
    const label = labels.join(' ').toLowerCase();
    const key = JSON.stringify([type, name, id, autocomplete]);
    const field = (purpose, role) => ({element, purpose, role, key, label, autocomplete, limit: element.maxLength});
    const card = cardRole(autocomplete, label);
    if (card) return field(6, card);
    if (select || type === 'month' || autocomplete.includes('cc-') || /card|payment|security code|verification value/.test(label)) return null;
    if (autocomplete.includes('one-time-code') || /otp|authenticator|verification[ -]?code|2fa|mfa|(sms|email|login) code/.test(label))
        return field(4, 'code');
    if (type === 'password') return autocomplete.includes('new-password') ? field(3, 'new') : field(2, 'password');
    if (autocomplete.includes('password') || /password|passcode/.test(label)) return null;
    if (type === 'email' || /username|email/.test(autocomplete) || /user ?name|login|e-?mail/.test(label))
        return field(1, 'username');
    return type === 'text' && (name || id) ? field(5, 'unlabelled') : null;
}

function accountFields(emit, enabled, markFilled) {
    let current, retired, observed, serial = 0, queued = false;
    const encoder = new TextEncoder();

    function groupFor(focus) {
        const field = fieldFor(focus);
        if (!field || !visibleField(focus)) return null;
        const form = focus.form, scope = accountForm(form, true);
        if (!scope) return null;
        let controls = scope.controls;
        if (!controls) {
            controls = [];
            const walk = document.createTreeWalker(document, NodeFilter.SHOW_ELEMENT);
            for (let n = 0, e; (e = walk.nextNode()); ++n) {
                if (n >= 2048) return null;
                if (e instanceof HTMLInputElement || e instanceof HTMLSelectElement) controls.push(e);
            }
        }
        const members = [];
        for (const element of controls) {
            if (element.form !== form) continue;
            const candidate = element === focus ? field : fieldFor(element);
            if (!candidate) continue;
            if (element !== focus && !((field.purpose <= 2 && candidate.purpose <= 3) ||
                (field.purpose === 6 && candidate.purpose === 6) ||
                (field.purpose === 4 && field.limit === 1 && candidate.purpose === 4 && candidate.limit === 1))) continue;
            if (!visibleField(element)) continue;
            members.push(candidate);
            if (members.length >= 24) return null;
        }
        if (!members.includes(field)) return null;
        if (field.purpose === 6 && new Set(members.map(m => m.role)).size !== members.length) return null;
        const combined = field.purpose <= 2 && members.length === 2 &&
            members.some(m => m.role === 'username') && members.some(m => m.role === 'password');
        return {field, form, action: scope.action, members, combined};
    }

    // The input's autocomplete property reflects valid tokens in their
    // canonical order. Only the final webauthn token opts a field in.
    function passkeyField(field) {
        return (field.purpose === 1 || field.purpose === 2) &&
            field.element.autocomplete.endsWith(' webauthn');
    }

    // The renderer keeps the element references. Browser receives only a
    // field description and visible account names to rank the suggestions.
    function details(group) {
        const {field, members, combined} = group;
        const info = {key: field.key, combined, empty: members.every(m => !m.element.value),
            webauthn: passkeyField(field), declared: field.autocomplete.includes('one-time-code')};
        if (field.purpose === 3 || field.purpose >= 5) return info;
        const shown = new Set();
        function account(text) {
            if (text && text.length <= 254 && shown.size < 12) shown.add(text.toWellFormed());
        }
        for (const m of members) {
            if (m.role === 'username') account(m.element.value);
        }
        function notice(text, ownLabel) {
            if (field.purpose !== 4) return;
            info.sms ||= /sms|texted|text message|sent to your phone|by text/i.test(text);
            info.mail ||= /inbox|e-?mailed/i.test(text) ||
                (/e-?mail/i.test(text) && (ownLabel || /code|sent|check/i.test(text)));
            info.app ||= /authenticator|totp|verification app/i.test(text);
        }
        notice(field.label, true);
        const walk = document.createTreeWalker(document, NodeFilter.SHOW_TEXT | NodeFilter.SHOW_ELEMENT);
        for (let n = 0, node; n < 768 && (node = walk.nextNode()); ++n) {
            if (node.nodeType !== Node.TEXT_NODE || node.length > 512) continue;
            const text = node.data.trim(), parent = node.parentElement;
            if (!text || !parent || parent.closest('script,style,template,noscript,textarea,select,[contenteditable],[hidden],[inert],[aria-hidden=true]') ||
                !parent.checkVisibility({opacityProperty: true, visibilityProperty: true})) continue;
            notice(text, false);
            const named = text.match(/^(?:signing in as|signed in as|continue as|username:)\s+(.+)$/i);
            if (named) account(named[1].trim());
            if (text.includes('@')) {
                for (const part of text.split(/[\s<>()]/)) {
                    if (part.includes('@')) account(part.replace(/^[.,:;]+|[.,:;]+$/g, ''));
                }
            }
        }
        info.shown = [...shown];
        if (field.purpose === 4) {
            const digits = field.limit === 1 ? members.length : field.limit;
            if (digits >= 4 && digits <= 12) info.digits = digits;
        }
        return info;
    }

    function clear() {
        if (!current) return;
        current = null;
        emit({type: 'view_login_field', ticket: 0, origin: location.origin, purpose: 0, field_key: ''});
    }

    // Loading an image above the field can move it without resizing it.
    // Watch for layout shifts only while a field has focus.
    const sizes = new ResizeObserver(schedule);
    const shifts = PerformanceObserver.supportedEntryTypes.includes('layout-shift') ? new PerformanceObserver(schedule) : null;
    const eligibility = new MutationObserver(() => {
        if (current && !sameGroup(current.group, groupFor(observed))) clear();
        refresh();
    });
    function leave() {
        clear();
        observed = retired = null;
        sizes.disconnect();
        shifts?.disconnect();
        eligibility.disconnect();
    }
    function schedule() {
        if (!observed || retired || queued) return;
        queued = true;
        requestAnimationFrame(() => {
            queued = false;
            refresh();
        });
    }
    function refresh() {
        const focus = enabled() && document.activeElement;
        if (focus !== observed) {
            leave();
            if (!fieldFor(focus)) return;
            observed = focus;
            sizes.observe(focus);
            shifts?.observe({type: 'layout-shift'});
            eligibility.observe(focus, {attributeFilter: ['autocomplete', 'type', 'form', 'id', 'name', 'readonly', 'disabled', 'hidden', 'inert', 'aria-disabled', 'aria-hidden']});
        }
        if (!observed || retired || !document.hasFocus()) return;
        if (!visibleField(observed)) return clear();
        const r = observed.getBoundingClientRect();
        const px = n => Math.round(n * devicePixelRatio);
        const box = {x: px(r.x), y: px(r.y), width: px(r.width), height: px(r.height)};
        const anchor = JSON.stringify(box);
        if (anchor === current?.anchor) return;
        const group = groupFor(observed);
        if (!group || box.width < 1 || box.height < 1) return clear();
        const info = {...details(group), ...box};
        let key = JSON.stringify(info);
        if (encoder.encode(key).length > 8192) {
            delete info.shown;
            key = JSON.stringify(info);
            if (encoder.encode(key).length > 8192) return clear();
        }
        // Scrolling can move the popup while the same form still owns a
        // conditional request. A blur, replacement or edited form gets a new ticket.
        const moved = info.webauthn && current && sameGroup(current.group, group);
        const ticket = moved ? current.ticket : ++serial;
        current = {ticket, origin: location.origin, anchor, group, sms: info.sms, mail: info.mail, app: info.app};
        emit({type: 'view_login_field', ticket, origin: current.origin, purpose: group.field.purpose, field_key: key});
    }

    document.addEventListener('focusin', e => { if (e.isTrusted) refresh(); }, true);
    document.addEventListener('focusout', e => {
        // The Passwords window can temporarily own the keyboard while the
        // same field remains active in this document.
        if (e.isTrusted && e.target !== document.activeElement) leave();
    }, true);
    document.addEventListener('visibilitychange', refresh);
    addEventListener('pagehide', leave);
    addEventListener('focus', refresh);
    addEventListener('resize', schedule);
    document.addEventListener('scroll', schedule, {capture: true, passive: true});

    function sameGroup(old, fresh) {
        return fresh && fresh.field.element === old.field.element && fresh.form === old.form &&
            fresh.action === old.action && fresh.members.length === old.members.length &&
            fresh.members.every((m, i) => {
                const original = old.members[i];
                return original.element === m.element && original.role === m.role && original.key === m.key &&
                    original.limit === m.limit && original.label === m.label;
            });
    }

    function optionFor(select, role, text) {
        if (select.options.length > 512) return null;
        function matches(item) {
            const value = item.trim().toLowerCase();
            if (value === text.toLowerCase()) return true;
            if (role === 'year' && text.length === 4) return value === text.slice(-2);
            if (role !== 'month') return false;
            const month = Number(text);
            const names = ['jan','feb','mar','apr','may','jun','jul','aug','sep','oct','nov','dec'];
            return month >= 1 && month <= 12 && (Number(value) === month || value.startsWith(names[month - 1]));
        }
        let found = null;
        for (const option of select.options) {
            if (option.matches(':disabled') || !(matches(option.label) || matches(option.value))) continue;
            if (found) return null;
            found = option;
        }
        return found;
    }

    function cardValue({element, role, limit}, card) {
        if (role === 'year' && limit === 2) return card.year.slice(-2);
        if (role !== 'expiry') return card[role];
        const {month, year} = card;
        if (!month || !year) return '';
        if (element.type === 'month') return year + '-' + month;
        const pattern = element.placeholder.toLowerCase();
        const digits = limit === 4 || limit === 6 || element.type === 'number';
        const fullYear = limit === 6 || (pattern.includes('yyyy') && (limit < 0 || limit >= 7));
        const spaced = pattern.includes(' / ') && (limit < 0 || limit >= (fullYear ? 9 : 7));
        const separator = digits ? '' : spaced ? ' / ' : pattern.includes('mm-') ? '-' : '/';
        return month + separator + (fullYear ? year : year.slice(-2));
    }

    // Check the entire edit before changing the first control. In particular
    // a short maxlength cannot leave a partial password or card number.
    function plan(group, purpose, value) {
        const {field, members, combined} = group;
        if (typeof value !== 'string' || !value || value.length > 16384) return null;
        if (purpose === 7 && combined) {
            const pair = JSON.parse(value);
            return ['username', 'password'].filter(role => pair[role] !== '').map(role =>
                [members.find(m => m.role === role), pair[role]]);
        }
        if (purpose !== field.purpose && !(purpose === 1 && field.purpose === 5)) return null;
        if (purpose === 6) {
            const card = JSON.parse(value);
            return members.map(m => [m, cardValue(m, card)]).filter(([, text]) => text);
        }
        if (purpose === 4) {
            if (value.length > 12) return null;
            if (field.limit === 1) {
                if (!/^[0-9]{4,12}$/.test(value) || value.length !== members.length) return null;
                return members.map((m, i) => [m, value[i]]);
            }
        }
        return [[field, value]];
    }

    return function fillField(request) {
        if (request === undefined) {
            refresh();
            return false;
        }
        if (!current || request.ticket !== current.ticket || request.origin !== current.origin) return false;
        const {group, origin, sms, mail, app} = current;
        const focus = group.field.element;
        // A passkey completes a pending sign-in without editing the form.
        // Recheck the exact control after returning from Passwords.
        if (request.passkey) {
            return enabled() && document.hasFocus() && document.activeElement === focus &&
                passkeyField(group.field) && !!sameGroup(group, groupFor(focus));
        }
        // Retire the ticket even on failure. Filling cannot reopen the
        // suggestions until focus leaves the control.
        current = null;
        retired = focus;
        const valid = () => retired === focus && enabled() && location.origin === origin &&
            document.hasFocus() && document.activeElement === focus && sameGroup(group, groupFor(focus));
        if (!valid() || (request.require_empty && group.members.some(m => m.element.value))) return false;
        if (group.field.purpose === 4) {
            const now = details(group);
            if (now.sms !== sms || now.mail !== mail || now.app !== app) return false;
        }
        let edits;
        try {
            edits = plan(group, request.purpose, request.value);
        } catch {
            return false;
        }
        if (!edits?.length) return false;
        for (const [m, text] of edits) {
            if (typeof text !== 'string' || !text || !text.isWellFormed() || (m.limit >= 0 && text.length > m.limit)) return false;
            if (m.element instanceof HTMLSelectElement && !optionFor(m.element, m.role, text)) return false;
        }

        // The username goes first. A site handler can move focus, replace
        // the password field or redirect the form in either event.
        for (const [{element, role}, text] of edits) {
            if (!valid() || (request.require_empty && element.value)) return false;
            const select = element instanceof HTMLSelectElement;
            const option = select && optionFor(element, role, text);
            if (select && !option) return false;
            const unchanged = () => select ? element.options[element.selectedIndex] === option : element.value === text;
            if (select) element.selectedIndex = option.index;
            else element.value = text;
            if (!unchanged()) return false;
            markFilled(element);
            element.dispatchEvent(new Event('input', {bubbles: true, composed: true}));
            if (!valid() || !unchanged()) return false;
            element.dispatchEvent(new Event('change', {bubbles: true}));
            if (!valid() || !unchanged()) return false;
        }
        return true;
    };
}
)JS"
