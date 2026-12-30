#include "Browser.h"
#include "include/base/cef_bind.h"
#include "include/cef_devtools_message_observer.h"
#include "include/cef_parser.h"
#include "include/wrapper/cef_closure_task.h"
#include <chrono>
#include <cstdlib>
#include <optional>
#include <string.h>
#include <utility>

namespace {

constexpr char worldName[] = "Olo Passwords";
constexpr char bindingName[] = "oloAccountEvent";

// Nothing in this world handles a field until the host has matched its
// execution context to the committed main frame. Only data arguments
// to callFunctionOn carry a value chosen in Passwords.
constexpr char controller[] = R"JS((() => {
    'use strict';
    if (self !== top || !isSecureContext || self.origin !== location.origin ||
        !(location.protocol === 'https:' || (location.protocol === 'http:' &&
            ['localhost','127.0.0.1','[::1]'].includes(location.hostname))) ||
        typeof globalThis.oloAccounts === 'function') return;
    const doc = document;
    let stamp = '', fill, canFill = false, canSave = false;
    function live() {
        return doc === document && !doc.hidden && !doc.prerendering && isSecureContext &&
            self === top && self.origin === location.origin && !location.username && !location.password;
    }
    function emit(event) {
        if (!stamp || event.origin !== location.origin || typeof globalThis.oloAccountEvent !== 'function') return;
        if (event.type === 'view_login_field') {
            if (event.ticket && (!canFill || !live())) return;
        } else if (event.type !== 'view_offer_login' || !canSave || !live()) return;
        globalThis.oloAccountEvent(JSON.stringify({...event, stamp}));
    }
)JS"
#include "AccountFields.inc"
#include "AccountSave.inc"
#include "AccountSetup.inc"
R"JS(
    Object.defineProperty(globalThis, 'oloAccounts', {value: function(action, origin, token, a, b, empty, value, deadline) {
        if (origin !== location.origin || doc !== document || self.origin !== origin) return false;
        if (action === 'configure') {
            canFill = canSave = false;
            if (fill) fill();
            stamp = token;
            canFill = a;
            canSave = b;
            if (!fill && (canFill || canSave)) {
                const mark = accountSave(emit, () => canSave && live());
                fill = accountFields(emit, () => canFill && live(), mark);
            }
            if (canFill) fill();
            return true;
        }
        if (!canFill || token !== stamp || !live() || !doc.hasFocus()) return false;
        if (action === 'scan') return accountSetup();
        if (action === 'passkey') return fill({ticket:a, passkey:true, origin});
        if (action !== 'fill' || Date.now() > deadline) return false;
        return fill({ticket:a, purpose:b, require_empty:empty, value, origin});
    }});
})())JS";

std::string secureOrigin(const CefString& url)
{
    CefURLParts parsed;
    if (url.length() > 8192 || !CefParseURL(url, parsed) || parsed.username.length || parsed.password.length || !parsed.host.length)
        return {};
    CefString scheme(&parsed.scheme);
    CefString host(&parsed.host);
    if (scheme != "https" && !(scheme == "http" && (host == "localhost" || host == "127.0.0.1" || host == "[::1]")))
        return {};
    auto site = CefString(&parsed.origin).ToString();
    if (site.ends_with('/'))
        site.pop_back();
    return site.size() <= 270 ? site : std::string();
}

void clearStrings(Json& object)
{
    if (!object.is_object())
        return;
    for (auto& item : object) {
        if (auto* text = item.get_ptr<std::string*>())
            explicit_bzero(text->data(), text->size());
    }
}

// A binding delivers one flat object. Clear both the serialized message
// and the decoded fields on every return, including a refused submission.
struct Message {
    Json data;
    ~Message() { clearStrings(data); }
};

void clearText(CefString& text)
{
    auto* data = text.GetWritableStruct();
    if (data && data->str)
        explicit_bzero(data->str, data->length * sizeof(*data->str));
}

CefRefPtr<CefDictionaryValue> argument(CefRefPtr<CefListValue> args)
{
    auto index = args->GetSize();
    args->SetDictionary(index, CefDictionaryValue::Create());
    return args->GetDictionary(index);
}

} // namespace

class Accounts::Connection final : public CefDevToolsMessageObserver {
public:
    explicit Connection(Page& page)
        : page_(page)
    {
    }

    void settings(const Json&);
    void commit(const std::string& url, bool success);
    void navigation(CefRefPtr<CefRequest>, bool redirect);
    void fill(const Json&);
    void scan(uint64_t request);
    uint64_t passkeyTicket() const;
    void validatePasskey(uint64_t ticket, std::function<void(bool)> done);
    void close();
    void OnDevToolsEvent(CefRefPtr<CefBrowser>, const CefString&, const void*, size_t) override;
    void OnDevToolsMethodResult(CefRefPtr<CefBrowser>, int, bool, const void*, size_t) override;
    void OnDevToolsAgentDetached(CefRefPtr<CefBrowser>) override;

private:
    struct World {
        std::string frame;
        std::string unique;
    };
    struct Field {
        uint64_t ticket = 0;
        int local = 0;
        int purpose = 0;
        bool combined = false;
        bool passkey = false;
    };
    using Clock = std::chrono::steady_clock;
    bool current() const;
    void attach();
    void identify();
    void configure();
    void forgetContext();
    void forgetField();
    void finishValidation(int id, bool accepted);
    void clearSubmission();
    void expireSubmission(uint64_t);
    void event(CefRefPtr<CefDictionaryValue>);
    void offer(Json&);
    void field(Json&);
    int call(CefRefPtr<CefListValue> args, bool wait = false);
    CefRefPtr<CefListValue> arguments(const char* action) const;
    void filled(uint64_t ticket, bool accepted);

    Page& page_;
    bool closed_ = false;
    bool installed_ = false;
    bool enabled_ = false;
    bool saving_ = false;
    std::string origin_;
    uint64_t serial_ = 0;
    int frameQuery_ = 0;
    std::string frame_;
    std::map<int, World> worlds_;
    int context_ = 0;
    std::string stamp_;
    uint64_t counter_ = 0;
    Field field_;
    int filling_ = 0;
    uint64_t fillingTicket_ = 0;
    int scanning_ = 0;
    uint64_t scanRequest_ = 0;
    int validating_ = 0;
    uint64_t validatingTicket_ = 0;
    std::function<void(bool)> validation_;
    std::optional<Clock::time_point> post_;
    Clock::time_point offered_;
    uint64_t submission_ = 0;
    Message candidate_;

    IMPLEMENT_REFCOUNTING(Connection);
};

bool Accounts::Connection::current() const
{
    if (closed_ || page_.closing || !page_.browser || serial_ != page_.serial() || origin_.empty())
        return false;
    auto frame = page_.browser->GetMainFrame();
    return frame && frame->IsValid() && frame->IsMain() && secureOrigin(frame->GetURL()) == origin_;
}

void Accounts::Connection::filled(uint64_t ticket, bool accepted)
{
    page_.send("view_login_filled", { { "ticket", ticket }, { "accepted", accepted } });
}

void Accounts::Connection::forgetField()
{
    if (std::exchange(filling_, 0))
        filled(fillingTicket_, false);
    if (field_.ticket) {
        field_ = {};
        finishValidation(validating_, false);
        page_.owner.passkeys->passkeyFieldChanged(page_, 0);
        page_.send("view_login_field", { { "ticket", 0 }, { "origin", "" }, { "purpose", 0 }, { "field_key", "" } });
    }
}

void Accounts::Connection::forgetContext()
{
    forgetField();
    scanning_ = context_ = 0;
    stamp_.clear();
}

void Accounts::Connection::settings(const Json& cmd)
{
    bool enable = cmd.value("passwords", false) && cmd.value("accounts", false);
    bool save = cmd.value("passwords", false) && cmd.value("save_logins", false);
    if (enable == enabled_ && save == saving_)
        return;
    bool first = !enabled_ && !saving_;
    forgetField();
    clearSubmission();
    scanning_ = 0;
    enabled_ = enable;
    saving_ = save;
    auto host = page_.browser->GetHost();
    if (!first) {
        configure();
        if (!enable && !save) {
            forgetContext();
            frameQuery_ = 0;
            frame_.clear();
            worlds_.clear();
            auto params = CefDictionaryValue::Create();
            params->SetString("name", bindingName);
            host->ExecuteDevToolsMethod(0, "Runtime.removeBinding", params);
            host->ExecuteDevToolsMethod(0, "Runtime.disable", nullptr);
        }
        return;
    }
    attach();
    identify();
}

void Accounts::Connection::attach()
{
    auto host = page_.browser->GetHost();
    // Without Page.enable, Chromium runs the script on the initial blank
    // page but leaves the isolated world empty on the next navigation.
    host->ExecuteDevToolsMethod(0, "Page.enable", nullptr);
    host->ExecuteDevToolsMethod(0, "Runtime.enable", nullptr);
    auto binding = CefDictionaryValue::Create();
    binding->SetString("name", bindingName);
    binding->SetString("executionContextName", worldName);
    host->ExecuteDevToolsMethod(0, "Runtime.addBinding", binding);
    if (!installed_) {
        auto params = CefDictionaryValue::Create();
        params->SetString("source", controller);
        params->SetString("worldName", worldName);
        params->SetBool("runImmediately", true);
        installed_ = host->ExecuteDevToolsMethod(0, "Page.addScriptToEvaluateOnNewDocument", params) != 0;
    }
}

void Accounts::Connection::identify()
{
    frame_.clear();
    frameQuery_ = 0;
    if ((enabled_ || saving_) && !origin_.empty())
        frameQuery_ = page_.browser->GetHost()->ExecuteDevToolsMethod(0, "Page.getFrameTree", nullptr);
}

CefRefPtr<CefListValue> Accounts::Connection::arguments(const char* action) const
{
    auto args = CefListValue::Create();
    argument(args)->SetString("value", action);
    argument(args)->SetString("value", origin_);
    argument(args)->SetString("value", stamp_);
    return args;
}

int Accounts::Connection::call(CefRefPtr<CefListValue> args, bool wait)
{
    auto world = worlds_.find(context_);
    if (world == worlds_.end() || world->second.frame != frame_ || !current())
        return 0;
    auto params = CefDictionaryValue::Create();
    // Numeric context IDs can be reused after a process swap.
    params->SetString("uniqueContextId", world->second.unique);
    params->SetString("functionDeclaration", "function(...args){return globalThis.oloAccounts(...args)}");
    params->SetList("arguments", args);
    params->SetBool("returnByValue", true);
    params->SetBool("awaitPromise", wait);
    params->SetBool("silent", true);
    return page_.browser->GetHost()->ExecuteDevToolsMethod(0, "Runtime.callFunctionOn", params);
}

void Accounts::Connection::configure()
{
    if (frame_.empty() || !current())
        return;
    if (!context_) {
        for (const auto& [id, world] : worlds_) {
            if (world.frame == frame_) {
                context_ = id;
                break;
            }
        }
    }
    if (!context_)
        return;
    stamp_ = std::to_string(++counter_);
    auto args = arguments("configure");
    argument(args)->SetBool("value", enabled_);
    argument(args)->SetBool("value", saving_);
    if (!call(args))
        forgetContext();
}

void Accounts::Connection::fill(const Json& cmd)
{
    const auto ticket = cmd.at("ticket").get<uint64_t>();
    const int purpose = cmd.at("purpose");
    const auto& value = cmd.at("value").get_ref<const std::string&>();
    if (!enabled_ || !current() || !page_.visible || !ticket || ticket != field_.ticket || filling_)
        return filled(ticket, false);
    auto field = std::exchange(field_, Field {});
    if (field.passkey) {
        finishValidation(validating_, false);
        page_.owner.passkeys->passkeyFieldChanged(page_, 0);
    }
    bool matches = purpose == field.purpose || (field.purpose == 5 && purpose == 1) || (purpose == 7 && field.combined);
    if (!matches || purpose == 5 || value.empty() || value.size() > 16384)
        return filled(ticket, false);
    auto args = arguments("fill");
    argument(args)->SetInt("value", field.local);
    argument(args)->SetInt("value", purpose);
    argument(args)->SetBool("value", cmd.at("require_empty"));
    CefString secret(value);
    bool ready = argument(args)->SetString("value", secret);
    clearText(secret);
    using namespace std::chrono;
    argument(args)->SetDouble("value", duration_cast<milliseconds>(system_clock::now().time_since_epoch()).count() + 2500);
    fillingTicket_ = ticket;
    filling_ = ready ? call(args) : 0;
    if (!filling_)
        filled(ticket, false);
}

void Accounts::Connection::scan(uint64_t request)
{
    if (!request || !enabled_ || !current() || !page_.visible)
        return;
    scanRequest_ = request;
    scanning_ = call(arguments("scan"), true);
}

uint64_t Accounts::Connection::passkeyTicket() const
{
    return enabled_ && context_ && field_.passkey && current() && page_.visible ? field_.ticket : 0;
}

void Accounts::Connection::validatePasskey(uint64_t ticket, std::function<void(bool)> done)
{
    if (!ticket || ticket != passkeyTicket() || validating_)
        return done(false);
    // Only the renderer can verify that the field itself still exists
    // and that no form or input handler has moved focus since selection.
    auto args = arguments("passkey");
    argument(args)->SetInt("value", field_.local);
    int id = call(args);
    if (!id || !CefPostDelayedTask(TID_UI, base::BindOnce(&Connection::finishValidation, this, id, false), 1500))
        return done(false);
    validating_ = id;
    validatingTicket_ = ticket;
    validation_ = std::move(done);
}

void Accounts::Connection::finishValidation(int id, bool accepted)
{
    if (!id || id != validating_)
        return;
    validating_ = 0;
    auto done = std::move(validation_);
    done(accepted && validatingTicket_ == passkeyTicket());
}

void Accounts::Connection::field(Json& event)
{
    auto& local = event["ticket"];
    auto& purpose = event["purpose"];
    auto* key = event["field_key"].get_ptr<std::string*>();
    if (!enabled_ || !page_.visible || !local.is_number_unsigned() || local == 0 || local > INT32_MAX
        || !purpose.is_number_unsigned() || purpose < 1 || purpose > 6 || !key || key->size() > 8192)
        return forgetField();
    auto info = Json::parse(*key, nullptr, false);
    if (!info.is_object() || !info["key"].is_string() || info["key"].get_ref<const std::string&>().empty())
        return forgetField();
    info["offset_x"] = info["offset_y"] = 0;
    info["space"] = page_.view;
    info["document"] = serial_;
    info["main"] = true;
    info["card_frames"] = false;
    auto data = info.dump();
    if (data.size() > 9216)
        return forgetField();
    bool combined = purpose <= 2 && info["combined"] == true;
    bool passkey = purpose <= 2 && info["webauthn"] == true;
    if (!passkey || !field_.passkey || field_.local != local || field_.purpose != purpose || field_.combined != combined) {
        if (std::exchange(filling_, 0))
            filled(fillingTicket_, false);
        finishValidation(validating_, false);
        field_ = { ++counter_, local.get<int>(), purpose.get<int>(), combined, passkey };
        page_.owner.passkeys->passkeyFieldChanged(page_, passkeyTicket());
    }
    Json message = { { "ticket", field_.ticket }, { "purpose", field_.purpose }, { "origin", origin_ } };
    message["field_key"] = std::move(data);
    page_.send("view_login_field", std::move(message));
}

// The form's trusted submission and CEF's navigation callback use
// separate channels. Match the two in either order and never read the
// request body. A redirect to another origin cancels the offer.
void Accounts::Connection::clearSubmission()
{
    clearStrings(candidate_.data);
    candidate_.data = nullptr;
    submission_ = 0;
    post_.reset();
}

void Accounts::Connection::expireSubmission(uint64_t id)
{
    if (id == submission_)
        clearSubmission();
}

void Accounts::Connection::offer(Json& event)
{
    auto* user = event["username"].get_ptr<std::string*>();
    auto* secret = event["password"].get_ptr<std::string*>();
    if (!saving_ || !page_.visible || !user || user->size() > 512 || !secret || secret->empty() || secret->size() > 4096)
        return;
    auto now = Clock::now();
    if (submission_ || (post_ && now - *post_ > std::chrono::seconds(1)))
        clearSubmission();
    offered_ = now;
    submission_ = ++counter_;
    if (!CefPostDelayedTask(TID_UI, base::BindOnce(&Connection::expireSubmission, this, submission_), 30000))
        return clearSubmission();
    candidate_.data["origin"] = origin_;
    candidate_.data["username"] = std::move(event["username"]);
    candidate_.data["password"] = std::move(event["password"]);
}

void Accounts::Connection::navigation(CefRefPtr<CefRequest> request, bool redirect)
{
    if (!saving_ || !page_.visible || origin_.empty() || secureOrigin(request->GetURL()) != origin_)
        return clearSubmission();
    if (redirect)
        return;
    if (request->GetMethod() != "POST" || !current())
        return clearSubmission();
    auto now = Clock::now();
    if (post_ || (submission_ && now - offered_ > std::chrono::seconds(1)))
        clearSubmission();
    post_ = now;
}

void Accounts::Connection::commit(const std::string& url, bool success)
{
    auto origin = success ? secureOrigin(url) : std::string();
    // The window still has the submitting document until Navigation
    // sends its first state for the new document.
    if (saving_ && page_.visible && post_ && submission_ && origin == origin_ && page_.serial() == serial_ + 1
        && Clock::now() - offered_ < std::chrono::seconds(30))
        page_.send("view_offer_login", std::move(candidate_.data));
    clearSubmission();
    forgetContext();
    serial_ = page_.serial();
    origin_ = std::move(origin);
    if ((enabled_ || saving_) && !installed_)
        attach();
    identify();
}

void Accounts::Connection::event(CefRefPtr<CefDictionaryValue> data)
{
    auto source = worlds_.find(context_);
    if (source == worlds_.end() || source->second.frame != frame_ || stamp_.empty() || data->GetInt("executionContextId") != context_
        || data->GetString("name") != bindingName || !current())
        return;
    auto payload = data->GetString("payload");
    auto bytes = payload.ToString();
    clearText(payload);
    Message event { Json::parse(bytes, nullptr, false) };
    explicit_bzero(bytes.data(), bytes.size());
    auto& body = event.data;
    if (!body.is_object() || body["stamp"] != stamp_ || body["origin"] != origin_)
        return;
    if (enabled_ && body["type"] == "view_login_field")
        field(body);
    else if (saving_ && body["type"] == "view_offer_login")
        offer(body);
}

void Accounts::Connection::OnDevToolsEvent(CefRefPtr<CefBrowser>, const CefString& method, const void* bytes, size_t size)
{
    if (closed_ || (!enabled_ && !saving_) || page_.closing)
        return;
    if (method == "Runtime.executionContextsCleared") {
        forgetContext();
        worlds_.clear();
        return;
    }
    if (method != "Runtime.bindingCalled" && method != "Runtime.executionContextCreated" && method != "Runtime.executionContextDestroyed")
        return;
    if (!bytes || !size || size > 64 * 1024)
        return;
    auto value = CefParseJSON(bytes, size, JSON_PARSER_RFC);
    auto data = value ? value->GetDictionary() : nullptr;
    if (!data)
        return;
    if (method == "Runtime.bindingCalled")
        return event(data);
    if (method == "Runtime.executionContextDestroyed") {
        int id = data->GetInt("executionContextId");
        if (context_ == id)
            forgetContext();
        worlds_.erase(id);
        return;
    }
    auto context = data->GetDictionary("context");
    if (!context || context->GetString("name") != worldName)
        return;
    auto aux = context->GetDictionary("auxData");
    if (!aux || aux->GetType("isDefault") != VTYPE_BOOL || aux->GetBool("isDefault") || aux->GetString("type") != "isolated")
        return;
    auto frame = aux->GetString("frameId");
    auto unique = context->GetString("uniqueId");
    auto id = context->GetInt("id");
    if (frame.empty() || unique.empty() || id <= 0 || worlds_.size() >= 128)
        return;
    worlds_[id] = { frame.ToString(), unique.ToString() };
    if (!context_ && worlds_[id].frame == frame_)
        configure();
}

void Accounts::Connection::OnDevToolsMethodResult(CefRefPtr<CefBrowser>, int id, bool success, const void* bytes, size_t size)
{
    if (closed_ || !id || (id != frameQuery_ && id != filling_ && id != scanning_ && id != validating_))
        return;
    auto value = success && current() && bytes && size && size <= (2 << 20) + 4096 ? CefParseJSON(bytes, size, JSON_PARSER_RFC) : nullptr;
    auto data = value ? value->GetDictionary() : nullptr;
    if (id == frameQuery_) {
        frameQuery_ = 0;
        auto tree = data ? data->GetDictionary("frameTree") : nullptr;
        auto frame = tree ? tree->GetDictionary("frame") : nullptr;
        if (!frame || frame->HasKey("parentId") || secureOrigin(frame->GetString("url")) != origin_
            || secureOrigin(frame->GetString("securityOrigin")) != origin_)
            return;
        auto security = frame->GetString("secureContextType");
        if (security != "Secure" && security != "SecureLocalhost")
            return;
        frame_ = frame->GetString("id").ToString();
        configure();
        return;
    }
    auto result = data && enabled_ && page_.visible && context_ && !data->HasKey("exceptionDetails") ? data->GetDictionary("result") : nullptr;
    if (id == validating_)
        return finishValidation(id, result && result->GetBool("value"));
    if (id == filling_) {
        filling_ = 0;
        return filled(fillingTicket_, result && result->GetBool("value"));
    }
    scanning_ = 0;
    if (!result)
        return;
    auto image = result->GetString("value");
    if (!image.empty() && image.length() <= (2 << 20)) {
        Json reply = { { "request", scanRequest_ }, { "origin", origin_ } };
        reply["image"] = image.ToString();
        page_.send("view_otp_image", std::move(reply));
    }
    clearText(image);
}

void Accounts::Connection::OnDevToolsAgentDetached(CefRefPtr<CefBrowser>)
{
    if (!closed_) {
        forgetContext();
        clearSubmission();
        worlds_.clear();
        frame_.clear();
        frameQuery_ = 0;
        installed_ = false;
    }
}

void Accounts::Connection::close()
{
    closed_ = true;
    finishValidation(validating_, false);
    clearSubmission();
}

Accounts::Accounts() = default;
Accounts::~Accounts() = default;

void Accounts::startAccounts(const Json& cmd)
{
    auto& page = *static_cast<Page*>(this);
    if (page.owner.options.private_session || std::getenv("OLO_BROWSER_MASK_FIELDS"))
        return;
    if (!accounts_)
        accounts_ = new Connection(page);
    if (!accountObserver_ && cmd.value("passwords", false) && (cmd.value("accounts", false) || cmd.value("save_logins", false)))
        accountObserver_ = page.browser->GetHost()->AddDevToolsMessageObserver(accounts_);
    if (accountObserver_)
        accounts_->settings(cmd);
}

void Accounts::accountNavigation(CefRefPtr<CefRequest> request, bool redirect)
{
    if (accounts_)
        accounts_->navigation(request, redirect);
}

void Accounts::accountCommit(const std::string& url, bool success)
{
    if (accounts_)
        accounts_->commit(url, success);
}

uint64_t Accounts::passkeyFieldTicket() const
{
    return accounts_ ? accounts_->passkeyTicket() : 0;
}

void Accounts::validatePasskeyField(uint64_t ticket, std::function<void(bool)> done)
{
    if (!accounts_)
        return done(false);
    accounts_->validatePasskey(ticket, std::move(done));
}

bool Accounts::accountCommand(const std::string& type, const Json& cmd)
{
    if (type == "account_settings") {
        startAccounts(cmd);
    } else if (type == "fill_field") {
        if (accounts_)
            accounts_->fill(cmd);
        else
            static_cast<Page*>(this)->send("view_login_filled", { { "ticket", cmd.at("ticket") }, { "accepted", false } });
    } else if (type == "scan_otp_setup") {
        if (accounts_)
            accounts_->scan(cmd.at("request"));
    } else {
        return false;
    }
    return true;
}

void Accounts::closeAccounts()
{
    if (accounts_)
        accounts_->close();
    accountObserver_ = nullptr;
    accounts_ = nullptr;
}
