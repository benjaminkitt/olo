#include "Browser.h"
#include "include/base/cef_bind.h"
#include "include/cef_devtools_message_observer.h"
#include "include/cef_parser.h"
#include "include/wrapper/cef_closure_task.h"
#include <algorithm>
#include <chrono>
#include <utility>

// Chromium runs this closure in an isolated world of the main frame.
// Its weak references stay in the renderer. A query passes arguments as
// data, never as source. Child frames get no access to the closure.
static constexpr char documentScript[] = R"JS((() => {
    const doc = document;
    const ids = new WeakMap(), written = new WeakMap();
    let next = 0, targets = new Map();
    const roles = {
        A: 'link', BUTTON: 'button', TEXTAREA: 'textbox', SELECT: 'combobox',
        IMG: 'img', IFRAME: 'iframe', P: 'paragraph', NAV: 'navigation',
        MAIN: 'main', DIALOG: 'dialog', UL: 'list', OL: 'list', LI: 'listitem',
        TABLE: 'table', TR: 'row', TH: 'columnheader', TD: 'cell',
        H1: 'heading', H2: 'heading', H3: 'heading', H4: 'heading', H5: 'heading', H6: 'heading'
    };
    const omit = 'script,style,noscript,template,object,embed,svg,canvas,[hidden],[inert],[aria-hidden=true],input[type=hidden]';
    const controls = 'input,select,textarea,[contenteditable],[role=textbox],[role=searchbox]';
    const sensitive = /pass(word|code)?|secret|token|auth|login|user.?name|pin\b|otp|mfa|2fa|verif|code|cc-|cvv|cvc|card|payment|credit|bank|account|ssn|social.?security|birth|address|street|postal|zip|e.?mail|tel\b|phone|name\b/i;
    const privateText = /@|\d(?:[\s.-]?\d){3,}/;
    function clean(text) {
        if (!text || text.length > 2048 || privateText.test(text)) return '';
        return text.trim().replace(/\s+/g, ' ').toWellFormed();
    }
    function hidden(e) {
        if (e.matches(omit)) return true;
        const style = getComputedStyle(e);
        return style.display === 'none' || style.visibility !== 'visible' || style.opacity === '0';
    }
    // Only rendered text contributes to a name. In particular a label
    // never incorporates any value from a nested control.
    function text(root) {
        if (!(root instanceof Element) || hidden(root) || root.closest(controls) || root.closest(omit)) return '';
        const stack = [root.firstChild];
        let result = '';
        for (let n = 0; stack.length && n < 64 && result.length <= 2048; ++n) {
            const child = stack.pop();
            if (!child) continue;
            if (child.nextSibling) stack.push(child.nextSibling);
            if (child.nodeType === 3) {
                if (child.length <= 2048) result += ' ' + child.data;
            } else if (child.nodeType === 1 && !hidden(child) && !child.matches(controls)) {
                stack.push(child.firstChild);
            }
        }
        return clean(result);
    }
    function roleOf(e) {
        if (e.tagName === 'INPUT') {
            if (['checkbox','radio'].includes(e.type)) return e.type;
            if (['button','submit','reset','image'].includes(e.type)) return 'button';
            if (e.type === 'range') return 'slider';
            return 'textbox';
        }
        return clean(e.getAttribute('role')).split(' ')[0] || roles[e.tagName] || (e.tabIndex >= 0 ? 'button' : '');
    }
    function nameOf(e, role) {
        const refs = e.getAttribute('aria-labelledby');
        if (refs && refs.length <= 512) {
            const labels = refs.trim().split(/\s+/).slice(0, 4).map(id => text(doc.getElementById(id)));
            if (labels.some(Boolean)) return clean(labels.join(' '));
        }
        return clean(e.getAttribute('aria-label')) || text(e.labels?.[0]) || clean(e.getAttribute('alt'))
            || (['button','link','heading','switch','tab','radio','checkbox','option'].includes(role) ? text(e) : '')
            || clean(e.getAttribute('placeholder')) || clean(e.getAttribute('title'));
    }
    function protectedField(e, role, name) {
        if (e.isContentEditable || e.matches('[contenteditable]')) return true;
        if (!e.matches('textarea,select') && role !== 'textbox' && role !== 'searchbox' && role !== 'combobox') return false;
        if (!e.matches('input,textarea,select') || (e.tagName === 'INPUT' && !['text','search'].includes(e.type))) return true;
        if (sensitive.test(name)) return true;
        for (const key of ['autocomplete','inputmode','name','id','aria-label','placeholder','title']) {
            const attr = e.getAttribute(key);
            if (attr && (attr.length > 256 || sensitive.test(attr) ||
                (key === 'autocomplete' && !/^(off|on)$/i.test(attr)) ||
                (key === 'inputmode' && !/^(text|search)$/i.test(attr)))) return true;
        }
        return false;
    }
    const disabled = e => e.matches(':disabled') || !!e.closest('[aria-disabled=true],[inert]');
    const editable = e => !e.readOnly && (e.tagName === 'TEXTAREA' ||
        (e.tagName === 'INPUT' && ['text','search'].includes(e.type)));
    function hit(e, r) {
        const x = Math.max(0, r.left), y = Math.max(0, r.top);
        const right = Math.min(innerWidth, r.right), bottom = Math.min(innerHeight, r.bottom);
        if (right <= x || bottom <= y) return null;
        return e.contains(doc.elementFromPoint((x + right) / 2, (y + bottom) / 2));
    }
    function snapshot(reader) {
        const nodes = [], live = new Map();
        let total = 0;
        const stack = [[doc.body, 0, 0]];
        for (let n = 0; stack.length && n < 8192 && nodes.length < 4096; ++n) {
            const [e, parent, depth] = stack.pop();
            if (!e) continue;
            if (e.nextSibling) stack.push([e.nextSibling, parent, depth]);
            const label = e.nodeType === 3;
            if (label ? e.length > 2048 : e.nodeType !== 1 || hidden(e)) continue;
            const role = label ? 'text' : roleOf(e);
            const name = label ? clean(e.data) : role ? nameOf(e, role) : '';
            const secret = !label && protectedField(e, role, name);
            const leaf = secret || ['textbox','searchbox','button','link','heading','combobox','iframe','img'].includes(role);
            const id = ids.get(e) || ++next;
            ids.set(e, id);
            if (!leaf && !label && e.firstChild && depth < 64)
                stack.push([e.firstChild, role ? id : parent, depth + 1]);
            if (!role || (label && !name)) continue;
            let box = e;
            if (label) {
                box = doc.createRange();
                box.selectNodeContents(e);
            }
            const r = box.getBoundingClientRect();
            if (!r.width || !r.height) continue;
            const node = {id, parent, role, name: secret ? '' : name, flags: secret ? 18 : 0,
                x: Math.round(r.x), y: Math.round(r.y), w: Math.round(r.width), h: Math.round(r.height)};
            if (!label && !secret) {
                const focused = doc.activeElement === e;
                if (focused) node.flags |= 1;
                if (disabled(e)) node.flags |= 2;
                if (editable(e)) node.flags |= 4;
                if (e.getAttribute('aria-selected') === 'true') node.flags |= 8;
                if (e.tagName === 'TEXTAREA') node.flags |= 32;
                if (e.tabIndex >= 0) node.flags |= 64;
                if (hit(e, r) === false) node.flags |= 128;
                if (e.required || e.getAttribute('aria-required') === 'true') node.flags |= 256;
                if (e.getAttribute('aria-invalid') === 'true') node.flags |= 512;
                if (['checkbox','radio','switch'].includes(role))
                    node.checked = e.tagName === 'INPUT' ? e.checked : e.getAttribute('aria-checked') === 'true';
                if (e.tagName === 'SELECT' && e.options.length <= 128) {
                    node.options = Array.from(e.options, opt => clean(opt.label));
                    node.value = node.options[e.selectedIndex] || '';
                } else if (editable(e) && ((reader && focused) || written.has(e))) {
                    const value = e.value;
                    if (value.length <= 8192 && value.isWellFormed() && !privateText.test(value) && ((reader && focused) || value === written.get(e))) {
                        node.value = value;
                        if (focused) {
                            node.start = Array.from(value.slice(0, e.selectionStart)).length;
                            node.end = Array.from(value.slice(0, e.selectionEnd)).length;
                            node.caret = e.selectionDirection === 'backward' ? node.start : node.end;
                        }
                    }
                }
            }
            total += JSON.stringify(node).length + 1;
            if (total > 384 * 1024) break;
            if (!label && !secret) live.set(id, [new WeakRef(e), role]);
            nodes.push(node);
        }
        targets = live;
        return JSON.stringify({width: innerWidth, height: innerHeight, nodes});
    }
    return function(op, id, payload, deadline) {
        if (doc !== document || !doc.body || doc.hidden) return false;
        if (!op || op === 7) return snapshot(op === 7);
        const args = JSON.parse(payload);
        const target = targets.get(id), e = target?.[0].deref();
        if (!e || !(e instanceof HTMLElement)) return false;
        function valid() {
            return Date.now() <= deadline && !doc.hidden && e.isConnected && e.ownerDocument === doc && roleOf(e) === target[1] &&
                !e.closest(omit) && !hidden(e) && !disabled(e) && !protectedField(e, target[1], args.name)
                && nameOf(e, target[1]) === args.name;
        }
        if (!valid()) return false;
        if (op === 4) {
            e.scrollIntoView({block: 'center', inline: 'nearest', behavior: 'instant'});
            return true;
        }
        if (!hit(e, e.getBoundingClientRect()) || !doc.hasFocus()) return false;
        e.focus({preventScroll: true});
        if (!valid() || !hit(e, e.getBoundingClientRect()) || !doc.hasFocus() || doc.activeElement !== e) return false;
        if (op === 1) {
            e.click();
            return true;
        }
        if (op === 5) return true;
        if (op === 9 && editable(e)) {
            if (e.value.length > 8192) return false;
            const chars = Array.from(e.value);
            const offsets = [args.anchor, args.focus];
            if (!offsets.every(n => Number.isInteger(n) && n >= 0 && n <= chars.length)) return false;
            const [a, b] = offsets.map(n => chars.slice(0, n).join('').length);
            e.setSelectionRange(Math.min(a,b), Math.max(a,b), a > b ? 'backward' : 'forward');
            return true;
        }
        if (typeof args.value !== 'string' || args.value.length > 8192) return false;
        if (op === 2 && editable(e)) {
            e.value = args.value;
            written.set(e, args.value);
        } else if (op === 3 && e.tagName === 'SELECT' && e.options.length <= 128) {
            const matches = Array.from(e.options).filter(opt => !disabled(opt) && clean(opt.label) === args.value);
            if (!args.value || matches.length !== 1) return false;
            e.selectedIndex = matches[0].index;
        } else return false;
        e.dispatchEvent(new Event('input', {bubbles: true, composed: true}));
        if (valid() && doc.activeElement === e) e.dispatchEvent(new Event('change', {bubbles: true}));
        return true;
    };
})())JS";

class Document::Observer final : public CefDevToolsMessageObserver {
public:
    void OnDevToolsMethodResult(CefRefPtr<CefBrowser> browser, int id, bool success, const void* bytes, size_t size) override
    {
        if (!browser->IsValid())
            return;
        auto client = browser->GetHost()->GetClient();
        auto* page = static_cast<Page*>(client.get());
        if (page && !page->closing)
            page->result(id, success, bytes, size);
    }

private:
    IMPLEMENT_REFCOUNTING(Observer);
};

void Document::reply(uint64_t request, bool accepted, std::string result)
{
    auto& page = *static_cast<Page*>(this);
    page.send("view_document_reply", { { "request", request }, { "space", page.view }, { "serial", page.serial() },
        { "frame_space", page.view }, { "frame_serial", 1 }, { "parent_space", 0 }, { "parent_serial", 0 },
        { "accepted", accepted }, { "result", std::move(result) } });
}

void Document::resetDocument()
{
    auto& page = *static_cast<Page*>(this);
    for (auto& [_, query] : pending_)
        reply(query.request, false);
    pending_.clear();
    bridge_.clear();
    observation_ = nullptr;
    if (std::exchange(watching_, false) && !page.closing)
        page.browser->GetHost()->SetAccessibilityState(STATE_DISABLED);
    dirty_ = false;
}

// CEF's raw accessibility updates can contain form values. They only
// invalidate the reader's snapshot. The next read filters the page again.
void Document::changed()
{
    if (watching_ && !std::exchange(dirty_, true))
        reply(0, false);
}

void Document::OnAccessibilityTreeChange(CefRefPtr<CefValue>)
{
    changed();
}

void Document::OnAccessibilityLocationChange(CefRefPtr<CefValue>)
{
    changed();
}

void Document::expire(uint64_t request)
{
    auto it = std::find_if(pending_.begin(), pending_.end(), [request](auto& entry) { return entry.second.request == request; });
    if (it != pending_.end()) {
        pending_.erase(it);
        reply(request, false);
    }
}

void Document::issue(Query query, const char* method, CefRefPtr<CefDictionaryValue> params)
{
    auto host = static_cast<Page*>(this)->browser->GetHost();
    if (int id = host->ExecuteDevToolsMethod(0, method, params))
        pending_.emplace(id, query);
    else
        reply(query.request, false);
}

void Document::document(const Json& cmd)
{
    auto& page = *static_cast<Page*>(this);
    const auto request = cmd.at("request").get<uint64_t>();
    const int op = cmd.at("operation");
    const auto node = cmd.at("node_id").get<int64_t>();
    const auto& payload = cmd.at("value").get_ref<const std::string&>();
    auto count = [&](int n) { page.send("view_document_count", { { "request", request }, { "count", n } }); };
    if (op == 8) {
        if (std::exchange(watching_, false)) {
            for (auto& [_, query] : pending_)
                reply(query.request, false);
            pending_.clear();
            page.browser->GetHost()->SetAccessibilityState(STATE_DISABLED);
        }
        return count(0);
    }
    const bool read = op == 0 || op == 7;
    const bool action = ((op >= 1 && op <= 5) || op == 9) && !bridge_.empty() && node > 0 && node <= INT32_MAX
        && cmd.at("space") == page.view && cmd.at("serial") == page.serial();
    if (!request || page.owner.options.private_session || !page.visible || !page.serial() || page.sensitive
        || (!read && !action) || payload.size() > 16384 || pending_.size() >= 8 || (bridge_.empty() && !pending_.empty()))
        return count(0);

    count(1);
    auto host = page.browser->GetHost();
    if (!observation_)
        observation_ = host->AddDevToolsMessageObserver(new Observer);
    // A renderer can exit before CEF delivers its result.
    if (!observation_ || !CefPostDelayedTask(TID_UI, base::BindOnce(&Document::expire, this, request), 2000))
        return reply(request, false);
    if (op == 7) {
        dirty_ = false;
        if (!std::exchange(watching_, true))
            host->SetAccessibilityState(STATE_ENABLED);
    }
    if (bridge_.empty())
        return issue({ request, Step::Frame }, "Page.getFrameTree", nullptr);
    invoke(request, op, node, payload);
}

void Document::invoke(uint64_t request, int operation, int64_t node, const std::string& payload)
{
    using namespace std::chrono;
    auto args = CefListValue::Create();
    auto arg = [&](int index) {
        auto value = CefDictionaryValue::Create();
        args->SetDictionary(index, value);
        return args->GetDictionary(index);
    };
    arg(0)->SetInt("value", operation);
    arg(1)->SetInt("value", static_cast<int>(node));
    arg(2)->SetString("value", payload);
    arg(3)->SetDouble("value", duration_cast<milliseconds>(system_clock::now().time_since_epoch()).count() + 1400);
    auto params = CefDictionaryValue::Create();
    params->SetString("objectId", bridge_);
    params->SetString("functionDeclaration", "function(...args) { return this(...args); }");
    params->SetList("arguments", args);
    params->SetBool("silent", true);
    params->SetBool("returnByValue", true);
    issue({ request, operation == 0 || operation == 7 ? Step::Read : Step::Act }, "Runtime.callFunctionOn", params);
}

void Document::result(int id, bool success, const void* bytes, size_t size)
{
    auto entry = pending_.extract(id);
    if (entry.empty())
        return;
    auto [request, step] = entry.mapped();
    auto& page = *static_cast<Page*>(this);
    if (!success || !bytes || !size || size > 2 * 1024 * 1024 || !page.visible || page.sensitive)
        return reply(request, false);
    auto value = CefParseJSON(bytes, size, JSON_PARSER_RFC);
    auto data = value ? value->GetDictionary() : nullptr;
    if (!data || data->HasKey("exceptionDetails"))
        return reply(request, false);
    if (step == Step::Frame) {
        auto tree = data->GetDictionary("frameTree");
        auto frame = tree ? tree->GetDictionary("frame") : nullptr;
        if (!frame || frame->GetString("id").empty())
            return reply(request, false);
        auto params = CefDictionaryValue::Create();
        params->SetString("frameId", frame->GetString("id"));
        params->SetString("worldName", "Olo accessibility");
        return issue({ request, Step::World }, "Page.createIsolatedWorld", params);
    }
    if (step == Step::World) {
        int context = data->GetInt("executionContextId");
        if (context <= 0)
            return reply(request, false);
        auto params = CefDictionaryValue::Create();
        params->SetString("expression", documentScript);
        params->SetInt("contextId", context);
        params->SetBool("silent", true);
        return issue({ request, Step::Install }, "Runtime.evaluate", params);
    }
    auto result = data->GetDictionary("result");
    if (!result)
        return reply(request, false);
    if (step == Step::Install) {
        bridge_ = result->GetString("objectId").ToString();
        if (bridge_.empty())
            return reply(request, false);
        return invoke(request, watching_ ? 7 : 0, 0, {});
    }
    if (step == Step::Act)
        return reply(request, result->GetBool("value"));
    auto text = result->GetString("value");
    if (text.empty() || text.length() > 512 * 1024)
        return reply(request, false);
    reply(request, true, text.ToString());
}
