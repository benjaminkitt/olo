#include "include/base/cef_callback.h"
#include "include/base/cef_compiler_specific.h"
#include "include/cef_app.h"
#include "include/cef_dom.h"
#include "include/cef_process_message.h"
#include "include/wrapper/cef_closure_task.h"
#include "Passkeys.h"
#include <map>
#include <set>
#include <string>

namespace {

bool sensitive_hint(const CefString& attribute)
{
    if (attribute.length() > 120)
        return true;
    auto text = attribute.ToString();
    for (char& c : text) {
        if (c >= 'A' && c <= 'Z')
            c += 'a' - 'A';
    }
    for (auto hint : { "password", "passcode", "one-time-code", "otp", "authenticator", "verification", "security code",
             "2fa", "mfa", "sms code", "email code", "login code", "cc-", "ccnum", "card", "payment", "cvv", "cvc", "csc",
             "expir", "expmonth", "expyear", "exp_", "exp-", "mm/yy" }) {
        if (text.find(hint) != std::string::npos)
            return true;
    }
    // A shipping address also contains the letters "pin".
    return text.starts_with("pin") || text.ends_with("pin") || text.find(" pin ") != std::string::npos;
}

bool sensitive_field(CefDOMNode& node)
{
    if (!node.IsElement() || (node.IsFormControlElement() && node.GetFormControlElementType() == DOM_FORM_CONTROL_TYPE_INPUT_PASSWORD))
        return true;
    for (auto name : { "autocomplete", "name", "id", "aria-label", "placeholder", "title" }) {
        if (sensitive_hint(node.GetElementAttribute(name)))
            return true;
    }
    return false;
}

// Recheck the field on each edit. A script can change a text field into a
// password or verification code field without transferring focus.
class Input final : public CefV8Handler {
    bool Execute(const CefString& name, CefRefPtr<CefV8Value>, const CefV8ValueList& args, CefRefPtr<CefV8Value>& result, CefString&) override
    {
        auto context = CefV8Context::GetCurrentContext();
        auto frame = context ? context->GetFrame() : nullptr;
        if (!frame || !frame->IsValid() || !frame->IsFocused() || !context->IsSame(frame->GetV8Context())) {
            result = CefV8Value::CreateUndefined();
            return true;
        }
        if (name == "allowed") {
            if (args.size() != 7 || !args[0]->IsString())
                return false;
            auto type = args[0]->GetStringValue();
            bool safe = type == "textarea" || type == "text" || type == "search" || type == "url";
            for (size_t i = 1; safe && i < args.size(); ++i)
                safe = args[i]->IsString() && !sensitive_hint(args[i]->GetStringValue());
            result = CefV8Value::CreateBool(safe);
            return true;
        }
        if (name == "check") {
            if (args.size() != 1 || !args[0]->IsString())
                return false;
            auto text = args[0]->GetStringValue();
            if (text.empty() || text.length() > 8192)
                return false;
            static int serial = 0;
            serial = serial == INT32_MAX ? 1 : serial + 1;
            auto message = CefProcessMessage::Create("Olo.Spelling");
            message->GetArgumentList()->SetInt(0, serial);
            message->GetArgumentList()->SetString(1, text);
            frame->SendProcessMessage(PID_BROWSER, message);
            result = CefV8Value::CreateInt(serial);
            return true;
        }
        auto message = CefProcessMessage::Create("Olo.Text");
        if (!args.empty()) {
            if (args.size() != 5 || !args[2]->IsInt() || !args[3]->IsInt())
                return false;
            auto data = message->GetArgumentList();
            for (size_t i : { 0, 1, 4 }) {
                if (!args[i]->IsString())
                    return false;
                auto value = args[i]->GetStringValue();
                if (value.length() > (i == 4 ? 16000 : 1024))
                    return false;
                data->SetString(i, value);
            }
            data->SetInt(2, args[2]->GetIntValue());
            data->SetInt(3, args[3]->GetIntValue());
        }
        frame->SendProcessMessage(PID_BROWSER, message);
        return true;
    }
    IMPLEMENT_REFCOUNTING(Input);
};

class Renderer final : public CefApp, public CefRenderProcessHandler {
public:
    CefRefPtr<CefRenderProcessHandler> GetRenderProcessHandler() override { return this; }

    void OnBrowserCreated(CefRefPtr<CefBrowser> browser, CefRefPtr<CefDictionaryValue> extra) override
    {
        if (extra && extra->GetBool("input_context"))
            inputContext.insert(browser->GetIdentifier());
        if (extra && extra->GetBool("spelling"))
            spellContext.insert(browser->GetIdentifier());
        if (extra && extra->GetBool("passkey_context"))
            passkeyContext.insert(browser->GetIdentifier());
    }

    void OnBrowserDestroyed(CefRefPtr<CefBrowser> browser) override
    {
        inputContext.erase(browser->GetIdentifier());
        spellContext.erase(browser->GetIdentifier());
        passkeyContext.erase(browser->GetIdentifier());
    }

    void OnContextCreated(CefRefPtr<CefBrowser> browser, CefRefPtr<CefFrame> frame, CefRefPtr<CefV8Context> context) override
    {
        if (passkeyContext.contains(browser->GetIdentifier()))
            return bindPasskeys(frame, context);
        if (!inputContext.contains(browser->GetIdentifier()))
            return;
        // Passwords and document queries create isolated worlds in this
        // same frame. Only the main world reports typing and spelling.
        auto main = frame->GetV8Context();
        if (!main || !context->IsSame(main))
            return;
        static constexpr char watch[] =
#include "Input.inc"
            ;
        CefRefPtr<Input> input = new Input;
        auto allowed = CefV8Value::CreateFunction("allowed", input);
        CefRefPtr<CefV8Value> install;
        CefRefPtr<CefV8Exception> error;
        if (context->Eval(watch, "", 1, install, error) && install && install->IsFunction())
            install->ExecuteFunction(nullptr, { allowed, CefV8Value::CreateFunction("publish", input) });
        if (!spellContext.contains(browser->GetIdentifier()))
            return;
        static constexpr char spelling[] =
#include "Spelling.inc"
            ;
        if (context->Eval(spelling, "", 1, install, error) && install && install->IsFunction()) {
            auto callback = install->ExecuteFunction(nullptr, { allowed, CefV8Value::CreateFunction("check", input) });
            if (callback && callback->IsFunction())
                spellingReplies[frame->GetIdentifier()] = { context, callback };
        }
    }

    void OnContextReleased(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame, CefRefPtr<CefV8Context> context) override
    {
        auto it = spellingReplies.find(frame->GetIdentifier());
        if (it != spellingReplies.end() && it->second.context->IsSame(context))
            spellingReplies.erase(it);
    }

    bool OnProcessMessageReceived(CefRefPtr<CefBrowser> browser, CefRefPtr<CefFrame> frame, CefProcessId source, CefRefPtr<CefProcessMessage> message) override
    {
        if (passkeyContext.contains(browser->GetIdentifier()))
            return receivePasskeys(frame, source, message);
        if (source == PID_BROWSER && message->GetName() == "Olo.Spelling") {
            auto it = spellingReplies.find(frame->GetIdentifier());
            auto args = message->GetArgumentList();
            if (it == spellingReplies.end() || !args || args->GetSize() != 4)
                return true;
            auto [context, callback] = it->second;
            if (!context->IsValid() || !context->IsSame(frame->GetV8Context()) || !context->Enter())
                return true;
            int revision = args->GetInt(0);
            auto action = args->GetString(1);
            auto result = callback->ExecuteFunction(nullptr, { CefV8Value::CreateInt(revision),
                CefV8Value::CreateString(action), CefV8Value::CreateString(args->GetString(2)) });
            if (action == "word" && frame->IsValid()) {
                auto reply = CefProcessMessage::Create("Olo.Spelling");
                auto data = reply->GetArgumentList();
                data->SetInt(0, revision);
                data->SetString(1, result && result->IsString() ? result->GetStringValue() : CefString());
                data->SetDouble(2, args->GetDouble(3));
                frame->SendProcessMessage(PID_BROWSER, reply);
            }
            context->Exit();
            return true;
        }
        if (source != PID_BROWSER || message->GetName() != "Olo.Input")
            return false;
        // Let Blink finish input handlers, including a slow beforeinput,
        // before Browser stops watching the request.
        auto reply = message->Copy();
        CefPostTask(TID_RENDERER, base::BindOnce([](CefRefPtr<CefFrame> frame, CefRefPtr<CefProcessMessage> reply) {
            if (frame && frame->IsValid())
                frame->SendProcessMessage(PID_BROWSER, reply);
        }, frame, reply));
        return true;
    }

    void OnFocusedNodeChanged(CefRefPtr<CefBrowser> browser, CefRefPtr<CefFrame> frame, CefRefPtr<CefDOMNode> node) override
    {
        if (!frame)
            frame = browser->GetMainFrame();
        if (!frame)
            return;
        auto message = CefProcessMessage::Create("Olo.Focus");
        auto args = message->GetArgumentList();
        bool editing = node && node->IsEditable();
        args->SetBool(0, editing);
        args->SetBool(1, editing && sensitive_field(*node));
        if (editing && node->IsElement()) {
            auto bounds = node->GetElementBounds();
            if (!bounds.IsEmpty()) {
                args->SetInt(2, bounds.x);
                args->SetInt(3, bounds.y);
                args->SetInt(4, bounds.width);
                args->SetInt(5, bounds.height);
            }
        }
        frame->SendProcessMessage(PID_BROWSER, message);
    }

private:
    struct SpellingReply {
        CefRefPtr<CefV8Context> context;
        CefRefPtr<CefV8Value> callback;
    };
    std::map<CefString, SpellingReply> spellingReplies;
    std::set<int> spellContext;
    std::set<int> inputContext;
    std::set<int> passkeyContext;
    IMPLEMENT_REFCOUNTING(Renderer);
};

}

// Chromium changes the stack canary when its Linux zygote forks.
NO_STACK_PROTECTOR int main(int argc, char** argv)
{
    return CefExecuteProcess(CefMainArgs(argc, argv), new Renderer, nullptr);
}
