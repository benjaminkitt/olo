#pragma once

#include "Engine.h"
#include "include/cef_client.h"
#include "include/cef_command_line.h"
#include "include/cef_v8.h"
#include <chrono>
#include <map>
#include <nlohmann/json.hpp>
#include <optional>
#include <set>

class Browser;
class Page;

inline constexpr char passkeyPage[] = "chrome-extension://hkppeecdkhblckofgiocnjofajngjklg/index.html";

// Only the packaged extension's own top-level document can send a request.
// The receiving client also checks which browser and frame sent the message.
inline void bindPasskeys(CefRefPtr<CefFrame> frame, CefRefPtr<CefV8Context> context)
{
    if (!frame->IsMain() || frame->GetURL() != passkeyPage)
        return;
    class Send final : public CefV8Handler {
        bool Execute(const CefString&, CefRefPtr<CefV8Value>, const CefV8ValueList& args, CefRefPtr<CefV8Value>& result, CefString&) override
        {
            auto current = CefV8Context::GetCurrentContext();
            auto source = current ? current->GetFrame() : nullptr;
            if (!source || !source->IsMain() || source->GetURL() != passkeyPage || !current->IsSame(source->GetV8Context())
                || args.size() != 1 || !args[0]->IsString())
                return false;
            auto text = args[0]->GetStringValue();
            if (text.length() > 24576)
                return false;
            auto message = CefProcessMessage::Create("Olo.Passkeys");
            message->GetArgumentList()->SetString(0, text);
            source->SendProcessMessage(PID_BROWSER, message);
            result = CefV8Value::CreateBool(true);
            return true;
        }
        IMPLEMENT_REFCOUNTING(Send);
    };
    context->GetGlobal()->SetValue("oloPasskeys", CefV8Value::CreateFunction("oloPasskeys", new Send), V8_PROPERTY_ATTRIBUTE_READONLY);
}

// Deliver replies as values. A signature or a user handle must never
// become part of the script source that Chromium can cache.
inline bool receivePasskeys(CefRefPtr<CefFrame> frame, CefProcessId source, CefRefPtr<CefProcessMessage> message)
{
    if (source != PID_BROWSER || message->GetName() != "Olo.Passkeys"
        || !frame || !frame->IsValid() || !frame->IsMain() || frame->GetURL() != passkeyPage)
        return false;
    auto args = message->GetArgumentList();
    if (!args || args->GetSize() != 2)
        return true;
    bool settings = args->GetType(0) == VTYPE_BOOL && args->GetType(1) == VTYPE_DOUBLE;
    if (!settings && (args->GetType(0) != VTYPE_DOUBLE || args->GetType(1) != VTYPE_STRING))
        return true;
    auto context = frame->GetV8Context();
    if (!context || !context->Enter())
        return true;
    auto callback = context->GetGlobal()->GetValue(settings ? "oloEnabled" : "oloComplete");
    if (callback && callback->IsFunction()) {
        if (settings)
            callback->ExecuteFunction(nullptr, { CefV8Value::CreateBool(args->GetBool(0)), CefV8Value::CreateDouble(args->GetDouble(1)) });
        else
            callback->ExecuteFunction(nullptr, { CefV8Value::CreateDouble(args->GetDouble(0)), CefV8Value::CreateString(args->GetString(1)) });
    }
    context->Exit();
    return true;
}

class Passkeys final : public CefClient, public CefLifeSpanHandler, public CefRenderHandler, public CefRequestHandler, public CefLoadHandler {
public:
    explicit Passkeys(Browser& owner)
        : owner(owner)
    {
    }

    static void configure(CefRefPtr<CefCommandLine>, const OloLaunch&);
    void settings(Page&, const nlohmann::json&);
    void answer(Page&, const nlohmann::json&);
    void passkeyFieldChanged(Page&, uint64_t ticket);
    void load(Page&, const std::string& url);
    void stop(Page&);
    void forget(Page&);
    void cancel(Page&);
    void shutdown();
    bool running() const { return !!bridge; }

    CefRefPtr<CefLifeSpanHandler> GetLifeSpanHandler() override { return this; }
    CefRefPtr<CefRenderHandler> GetRenderHandler() override { return this; }
    CefRefPtr<CefRequestHandler> GetRequestHandler() override { return this; }
    CefRefPtr<CefLoadHandler> GetLoadHandler() override { return this; }
    void GetViewRect(CefRefPtr<CefBrowser>, CefRect& rect) override { rect = CefRect(0, 0, 1, 1); }
    void OnPaint(CefRefPtr<CefBrowser>, PaintElementType, const RectList&, const void*, int, int) override { }
    bool OnBeforeBrowse(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, CefRefPtr<CefRequest>, bool, bool) override;
    void OnLoadError(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, cef_errorcode_t, const CefString&, const CefString&) override;
    void OnRenderProcessTerminated(CefRefPtr<CefBrowser>, TerminationStatus, int, const CefString&) override;
    void OnBeforeClose(CefRefPtr<CefBrowser>) override;
    bool OnProcessMessageReceived(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, CefProcessId, CefRefPtr<CefProcessMessage>) override;

private:
    struct Request {
        uint64_t id;
        uint64_t view;
        uint64_t document;
        std::string origin;
        std::string frame;
        bool conditional;
        uint64_t field = 0;
    };

    Page* match(const std::string& origin, const std::string& frame);
    void loadExtension();
    void activate();
    void resumeLoads(uint64_t revision);
    void validated(uint64_t ticket, bool valid);
    void clear();
    void finish(uint64_t request, const std::string& payload);
    void dismiss();

    Browser& owner;
    CefRefPtr<CefBrowser> bridge;
    std::set<uint64_t> enabled;
    std::map<uint64_t, std::string> deferred;
    std::optional<Request> pending;
    std::string assertion;
    uint64_t ticket = 0;
    uint64_t revision = 0;
    unsigned attempts = 0;
    std::chrono::steady_clock::time_point nextRecovery;
    bool ready = false;
    bool attaching = false;
    bool attached = false;
    bool unavailable = false;
    IMPLEMENT_REFCOUNTING(Passkeys);
};
