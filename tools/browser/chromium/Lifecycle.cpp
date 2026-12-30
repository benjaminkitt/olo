#include "Browser.h"
#include "include/base/cef_bind.h"
#include "include/cef_devtools_message_observer.h"
#include "include/cef_parser.h"
#include "include/wrapper/cef_closure_task.h"
#include <utility>

namespace {

// CEF can't tell us whether a script has a pending upload or a worker.
// Limit sleep to idle articles. Check in an isolated world so the page
// can't replace the DOM methods. No form contents leave the renderer.
constexpr char idleArticle[] = R"JS((() => {
    if (!document.hidden || document.readyState !== 'complete' || document.designMode !== 'off')
        return false;
    return !document.querySelector('form,input,textarea,select,[contenteditable],[role=textbox],'
        + 'iframe,frame,object,embed,audio,video,canvas,script,meta[http-equiv=refresh i]');
})())JS";

void report(Page& page, uint64_t request, bool sleeping, int blockers)
{
    page.send("view_lifecycle", { { "request", request }, { "sleeping", sleeping },
        { "discard", false }, { "blockers", blockers } });
}

}

class Lifecycle::Monitor final : public CefDevToolsMessageObserver {
public:
    explicit Monitor(Page& page)
        : page_(page)
    {
    }

    void sleep(uint64_t request)
    {
        if (pending_ || !eligible())
            return report(page_, request, false, 1);
        if (frozen_)
            return report(page_, request, true, 0);
        pending_ = request;
        if (!CefPostDelayedTask(TID_UI, base::BindOnce(&Monitor::expire, this, request), 2000))
            return wake();
        issue(Step::Frame, "Page.getFrameTree", nullptr);
    }

    void wake()
    {
        // The command can reach Chromium before its reply reaches us.
        bool resume = frozen_ || (pending_ && step_ == Step::Freeze);
        command_ = 0;
        auto request = std::exchange(pending_, 0);
        bool slept = std::exchange(frozen_, false);
        if (resume && !page_.closing)
            page_.browser->GetHost()->ExecuteDevToolsMethod(0, "Page.setWebLifecycleState", state("active"));
        if (request || slept)
            report(page_, request, false, request ? 1 : 0);
    }

    void OnDevToolsAgentDetached(CefRefPtr<CefBrowser>) override { wake(); }

    void OnDevToolsMethodResult(CefRefPtr<CefBrowser>, int id, bool success, const void* bytes, size_t size) override
    {
        // Chromium handles Page.setWebLifecycleState in the browser
        // process. Its reply can arrive before ExecuteDevToolsMethod
        // returns the ID. Match it once that call has returned.
        if (pending_ && step_ == Step::Freeze && !command_) {
            if (!CefPostTask(TID_UI, base::BindOnce(&Monitor::confirmFreeze, this, pending_, id, success)))
                wake();
            return;
        }
        if (!pending_ || id != command_)
            return;
        if (step_ == Step::Freeze)
            return confirmFreeze(pending_, id, success);
        if (!success || !eligible())
            return wake();
        if (!bytes || !size || size > 65536)
            return wake();
        auto value = CefParseJSON(bytes, size, JSON_PARSER_RFC);
        auto data = value ? value->GetDictionary() : nullptr;
        if (!data || data->HasKey("exceptionDetails"))
            return wake();
        auto params = CefDictionaryValue::Create();
        if (step_ == Step::Frame) {
            auto tree = data->GetDictionary("frameTree");
            auto frame = tree ? tree->GetDictionary("frame") : nullptr;
            if (!frame || frame->GetString("id").empty())
                return wake();
            params->SetString("frameId", frame->GetString("id"));
            params->SetString("worldName", "Olo tab sleep");
            return issue(Step::World, "Page.createIsolatedWorld", params);
        }
        if (step_ == Step::World) {
            int context = data->GetInt("executionContextId");
            if (context <= 0)
                return wake();
            params->SetInt("contextId", context);
            params->SetString("expression", idleArticle);
            params->SetBool("returnByValue", true);
            params->SetBool("silent", true);
            return issue(Step::Check, "Runtime.evaluate", params);
        }
        auto result = data->GetDictionary("result");
        if (!result || result->GetType("value") != VTYPE_BOOL || !result->GetBool("value"))
            return wake();
        issue(Step::Freeze, "Page.setWebLifecycleState", state("frozen"));
    }

private:
    enum class Step { Frame, World, Check, Freeze };

    bool eligible() const
    {
        return !page_.closing && !page_.visible && !page_.editing && !page_.sensitive && !page_.busy()
            && !page_.checking_close() && !page_.transferring() && page_.browser->GetFrameCount() == 1;
    }

    static CefRefPtr<CefDictionaryValue> state(const char* name)
    {
        auto params = CefDictionaryValue::Create();
        params->SetString("state", name);
        return params;
    }

    void issue(Step step, const char* method, CefRefPtr<CefDictionaryValue> params)
    {
        step_ = step;
        command_ = 0;
        command_ = page_.browser->GetHost()->ExecuteDevToolsMethod(0, method, params);
        if (!command_)
            wake();
    }

    void confirmFreeze(uint64_t request, int id, bool success)
    {
        if (pending_ != request || command_ != id)
            return;
        if (!success || !eligible())
            return wake();
        frozen_ = true;
        command_ = 0;
        report(page_, std::exchange(pending_, 0), true, 0);
    }

    // A pending request holds the page only until endLifecycle cancels it.
    void expire(uint64_t request)
    {
        if (request == pending_)
            wake();
    }

    Page& page_;
    Step step_ = Step::Frame;
    uint64_t pending_ = 0;
    int command_ = 0;
    bool frozen_ = false;
    IMPLEMENT_REFCOUNTING(Monitor);
};

Lifecycle::Lifecycle() = default;
Lifecycle::~Lifecycle() = default;

void Lifecycle::monitorLifecycle()
{
    auto& page = *static_cast<Page*>(this);
    monitor_ = new Monitor(page);
    lifecycleObserver_ = page.browser->GetHost()->AddDevToolsMessageObserver(monitor_);
}

void Lifecycle::endLifecycle()
{
    wake();
    lifecycleObserver_ = nullptr;
    monitor_ = nullptr;
}

void Lifecycle::lifecycle(const Json& command)
{
    auto request = command.at("request").get<uint64_t>();
    // Freezing keeps the document alive. CEF offers no assurance that
    // destroying it and loading the URL again would preserve its state.
    if (!request || !lifecycleObserver_ || command.at("discard").get<bool>())
        return report(*static_cast<Page*>(this), request, false, 1);
    monitor_->sleep(request);
}

void Lifecycle::wake()
{
    if (monitor_)
        monitor_->wake();
}
