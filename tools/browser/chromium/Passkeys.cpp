#include "Browser.h"
#include "include/cef_parser.h"
#include "include/cef_ssl_info.h"
#include "include/wrapper/cef_closure_task.h"
#include <cstdlib>
#include <filesystem>

namespace {

bool available(const OloLaunch& options)
{
    // Chromium interprets commas as separators between extension paths.
    return !options.private_session && !std::getenv("OLO_BROWSER_MASK_FIELDS")
        && std::string_view(options.bin).find(',') == std::string_view::npos;
}

std::string originOf(const CefString& url)
{
    CefURLParts parts;
    if (url.length() > 8192 || !CefParseURL(url, parts) || !parts.host.length || parts.username.length || parts.password.length)
        return {};
    auto host = CefString(&parts.host).ToString();
    auto scheme = CefString(&parts.scheme);
    if (scheme != "https" && !(scheme == "http" && (host == "localhost" || host.ends_with(".localhost"))))
        return {};
    auto origin = CefString(&parts.origin).ToString();
    if (origin.ends_with('/'))
        origin.pop_back();
    return origin;
}

}

void Passkeys::configure(CefRefPtr<CefCommandLine> line, const OloLaunch& options)
{
    if (!available(options))
        return;
    auto path = (std::filesystem::path(options.bin).parent_path() / "lib/chromium/passkeys").string();
    line->AppendSwitchWithValue("disable-extensions-except", path);
    line->AppendSwitchWithValue("load-extension", path);
}

void Passkeys::settings(Page& page, const Json& cmd)
{
    if (!available(owner.options) || !cmd.value("passwords", false) || !cmd.value("accounts", false)) {
        forget(page);
        return;
    }
    bool first = enabled.empty();
    enabled.insert(page.view);
    if (!bridge) {
        CefWindowInfo window;
        window.SetAsWindowless(0);
        CefBrowserSettings settings;
        settings.windowless_frame_rate = 1;
        attempts = 0;
        auto extra = CefDictionaryValue::Create();
        extra->SetBool("passkey_context", true);
        bridge = CefBrowserHost::CreateBrowserSync(window, this, passkeyPage, settings, extra, nullptr);
    } else if (first) {
        activate();
    }
}

bool Passkeys::OnBeforeBrowse(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame, CefRefPtr<CefRequest> request, bool, bool redirect)
{
    return redirect || !frame->IsMain() || request->GetURL() != passkeyPage;
}

void Passkeys::OnLoadError(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame, cef_errorcode_t error, const CefString&, const CefString& url)
{
    // Chromium registers unpacked extensions asynchronously after CEF's
    // context starts. Only this initial navigation can race registration.
    if (!ready && frame->IsMain() && url == passkeyPage && error == ERR_BLOCKED_BY_CLIENT && attempts < 3)
        CefPostDelayedTask(TID_UI, base::BindOnce(&Passkeys::load, this), 50 << (2 * attempts++));
}

void Passkeys::load()
{
    if (bridge && !ready && !owner.stopping)
        bridge->GetMainFrame()->LoadURL(passkeyPage);
}

void Passkeys::activate()
{
    if (!ready || !bridge || owner.stopping)
        return;
    auto frame = bridge->GetMainFrame();
    if (frame && frame->GetURL() == passkeyPage) {
        auto message = CefProcessMessage::Create("Olo.Passkeys");
        message->GetArgumentList()->SetBool(0, !enabled.empty());
        frame->SendProcessMessage(PID_RENDERER, message);
    }
}

// Chromium authenticates the origin and the ancestor chain but the proxy
// API omits the tab ID. A second tab at that origin, even hidden, makes the
// caller ambiguous. Check again after the person answers in Passwords.
Page* Passkeys::match(const std::string& origin)
{
    if (origin.empty() || origin.size() > 2048 || owner.stopping)
        return nullptr;
    Page* match = nullptr;
    for (const auto& [view, page] : owner.pages) {
        if (!page->browser)
            continue;
        auto frame = page->browser->GetMainFrame();
        if (!frame || originOf(frame->GetURL()) != origin)
            continue;
        if (match || !enabled.contains(view) || !frame->IsValid() || !page->visible || page->closing || page->checking_close() || !page->serial())
            return nullptr;
        auto entry = page->browser->GetHost()->GetVisibleNavigationEntry();
        if (!entry || !entry->IsValid() || originOf(entry->GetURL()) != origin)
            return nullptr;
        if (origin.starts_with("https:")) {
            auto ssl = entry->GetSSLStatus();
            if (!ssl || !ssl->IsSecureConnection() || CefIsCertStatusError(ssl->GetCertStatus()))
                return nullptr;
        }
        match = page.get();
    }
    return match;
}

bool Passkeys::OnProcessMessageReceived(CefRefPtr<CefBrowser> browser, CefRefPtr<CefFrame> frame,
    CefProcessId source, CefRefPtr<CefProcessMessage> message)
{
    if (source != PID_RENDERER || message->GetName() != "Olo.Passkeys" || !bridge || !bridge->IsSame(browser)
        || !frame || !frame->IsMain() || !frame->IsValid() || frame->GetURL() != passkeyPage || owner.stopping)
        return false;
    auto args = message->GetArgumentList();
    if (!args || args->GetSize() != 1 || args->GetType(0) != VTYPE_STRING)
        return true;
    auto text = args->GetString(0);
    if (text.length() > 24576)
        return true;
    auto event = Json::parse(text.ToString(), nullptr, false);
    if (!event.is_object())
        return true;
    if (event["kind"] == "ready") {
        ready = true;
        activate();
        return true;
    }
    if (!ready || !event["id"].is_number_unsigned())
        return true;
    auto id = event["id"].get<uint64_t>();
    if (event["kind"] == "cancel") {
        if (pending && pending->id == id)
            dismiss();
        return true;
    }
    auto& data = event["request"];
    if (pending || event["kind"] != "request" || !data.is_object() || !data["url"].is_string() || data["url"] != data["top"]
        || data["external"] != false || event["sameOriginWithAncestors"] != true) {
        finish(id, "");
        return true;
    }
    auto origin = data["url"].get<std::string>();
    auto* page = match(origin);
    if (!page) {
        finish(id, "");
        return true;
    }
    pending = Request { id, page->view, page->serial(), std::move(origin) };
    data["space"] = pending->view;
    data["document"] = pending->document;
    page->send("view_ask_passwords", { { "answer_id", ++ticket }, { "payload", data.dump() } });
    return true;
}

void Passkeys::answer(Page& page, const Json& cmd)
{
    if (!pending || pending->view != page.view || cmd.at("request") != ticket)
        return;
    const auto& payload = cmd.at("payload").get_ref<const std::string&>();
    bool valid = pending->document == page.serial() && match(pending->origin) == &page && payload.size() <= 24576;
    auto id = pending->id;
    pending.reset();
    finish(id, valid ? payload : "");
}

void Passkeys::finish(uint64_t id, const std::string& payload)
{
    if (!bridge || owner.stopping)
        return;
    auto frame = bridge->GetMainFrame();
    if (frame && frame->IsValid() && frame->GetURL() == passkeyPage) {
        auto message = CefProcessMessage::Create("Olo.Passkeys");
        auto args = message->GetArgumentList();
        args->SetDouble(0, id);
        args->SetString(1, payload);
        frame->SendProcessMessage(PID_RENDERER, message);
    }
}

void Passkeys::dismiss()
{
    if (!pending)
        return;
    auto page = owner.pages.find(pending->view);
    pending.reset();
    if (page != owner.pages.end())
        page->second->send("view_dismiss_passkey_prompt");
}

void Passkeys::cancel(Page& page)
{
    if (pending && pending->view == page.view) {
        auto id = pending->id;
        dismiss();
        finish(id, "");
    }
}

void Passkeys::forget(Page& page)
{
    cancel(page);
    if (enabled.erase(page.view) && enabled.empty())
        activate();
}

void Passkeys::OnRenderProcessTerminated(CefRefPtr<CefBrowser>, TerminationStatus, int, const CefString&)
{
    dismiss();
    shutdown();
}

void Passkeys::shutdown()
{
    if (bridge)
        bridge->GetHost()->CloseBrowser(true);
}

void Passkeys::OnBeforeClose(CefRefPtr<CefBrowser>)
{
    dismiss();
    ready = false;
    bridge = nullptr;
    owner.closed(0);
}
