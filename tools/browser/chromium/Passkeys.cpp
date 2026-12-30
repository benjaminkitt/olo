#include "Browser.h"
#include "include/cef_parser.h"
#include "include/cef_ssl_info.h"
#include "include/wrapper/cef_closure_task.h"
#include <cstdlib>
#include <filesystem>
#include <string.h>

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
        if (!bridge)
            return;
        first = true;
    }
    if (first) {
        attached = false;
        ++revision;
        attaching = !unavailable && CefPostDelayedTask(TID_UI, base::BindOnce(&Passkeys::resumeLoads, this, revision), 2500);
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
    if (ready || !frame->IsMain() || url != passkeyPage)
        return;
    if (error == ERR_BLOCKED_BY_CLIENT && attempts < 3
        && CefPostDelayedTask(TID_UI, base::BindOnce(&Passkeys::loadExtension, this), 50 << (2 * attempts++)))
        return;
    resumeLoads(revision);
}

void Passkeys::loadExtension()
{
    if (bridge && !ready && !owner.stopping) {
        auto frame = bridge->GetMainFrame();
        if (frame && frame->IsValid())
            frame->LoadURL(passkeyPage);
    }
}

void Passkeys::activate()
{
    if (!ready || !bridge || owner.stopping)
        return;
    attached = false;
    auto frame = bridge->GetMainFrame();
    if (frame && frame->GetURL() == passkeyPage) {
        auto message = CefProcessMessage::Create("Olo.Passkeys");
        message->GetArgumentList()->SetBool(0, !enabled.empty());
        message->GetArgumentList()->SetDouble(1, revision);
        frame->SendProcessMessage(PID_RENDERER, message);
    }
}

// A site can ask for passkeys in its first script. Hold at most one URL
// per tab while Chromium attaches the proxy, without blocking the UI.
void Passkeys::load(Page& page, const std::string& url)
{
    if (attaching && enabled.contains(page.view) && (url.starts_with("https:") || url.starts_with("http:"))) {
        deferred[page.view] = url;
        return;
    }
    page.browser->GetMainFrame()->LoadURL(url);
}

void Passkeys::stop(Page& page)
{
    deferred.erase(page.view);
}

void Passkeys::resumeLoads(uint64_t current)
{
    if (current != revision || !attaching)
        return;
    unavailable = !attached;
    attaching = false;
    auto loads = std::move(deferred);
    deferred.clear();
    for (const auto& [view, url] : loads) {
        auto page = owner.pages.find(view);
        if (!owner.stopping && page != owner.pages.end() && page->second->browser && !page->second->closing)
            load(*page->second, url);
    }
}

// Chromium supplies the frame ID to our extension after its RP and origin
// checks. Recheck the tab and its connection after the Passwords prompt.
Page* Passkeys::match(const std::string& origin, const std::string& frameId)
{
    if (!attached || origin.empty() || origin.size() > 2048 || frameId.empty() || frameId.size() > 41 || owner.stopping)
        return nullptr;
    for (const auto& [view, page] : owner.pages) {
        if (!page->browser)
            continue;
        auto frame = page->browser->GetMainFrame();
        if (!frame || frame->GetIdentifier() != frameId)
            continue;
        if (!enabled.contains(view) || !frame->IsValid() || originOf(frame->GetURL()) != origin
            || !page->visible || page->closing || page->checking_close() || !page->serial())
            return nullptr;
        auto entry = page->browser->GetHost()->GetVisibleNavigationEntry();
        if (!entry || !entry->IsValid() || originOf(entry->GetURL()) != origin)
            return nullptr;
        if (origin.starts_with("https:")) {
            auto ssl = entry->GetSSLStatus();
            if (!ssl || !ssl->IsSecureConnection() || CefIsCertStatusError(ssl->GetCertStatus()))
                return nullptr;
        }
        return page.get();
    }
    return nullptr;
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
    if (ready && event["kind"] == "attached") {
        if (event["revision"] == revision) {
            attached = event["attached"] == true && !enabled.empty();
            if (attached)
                unavailable = false;
            resumeLoads(revision);
        }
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
        || data["external"] != false || event["sameOriginWithAncestors"] != true
        || !event["frame"].is_string() || !data["conditional"].is_boolean()) {
        finish(id, "");
        return true;
    }
    auto origin = data["url"].get<std::string>();
    auto frameId = event["frame"].get<std::string>();
    auto* page = match(origin, frameId);
    if (!page) {
        finish(id, "");
        return true;
    }
    pending = Request { id, page->view, page->serial(), std::move(origin), std::move(frameId), data["conditional"].get<bool>() };
    if (pending->conditional)
        pending->field = page->passkeyFieldTicket();
    data["space"] = pending->view;
    data["document"] = pending->document;
    page->send("view_ask_passwords", { { "answer_id", ++ticket }, { "payload", data.dump() } });
    return true;
}

void Passkeys::answer(Page& page, const Json& cmd)
{
    if (!pending || pending->view != page.view || cmd.at("request") != ticket || !assertion.empty())
        return;
    const auto& payload = cmd.at("payload").get_ref<const std::string&>();
    bool valid = pending->document == page.serial() && match(pending->origin, pending->frame) == &page && payload.size() <= 24576;
    if (valid && !payload.empty() && pending->conditional) {
        if (pending->field && pending->field == page.passkeyFieldTicket()) {
            assertion = payload;
            page.validatePasskeyField(pending->field, [self = CefRefPtr<Passkeys>(this), id = ticket](bool ok) { self->validated(id, ok); });
            return;
        }
        valid = false;
    }
    finish(pending->id, valid ? payload : "");
    clear();
}

void Passkeys::passkeyFieldChanged(Page& page, uint64_t field)
{
    if (!pending || !pending->conditional || pending->view != page.view)
        return;
    if (pending->field && pending->field != field)
        cancel(page);
    else
        pending->field = field;
}

void Passkeys::validated(uint64_t id, bool valid)
{
    if (id != ticket || !pending || assertion.empty())
        return;
    auto* page = match(pending->origin, pending->frame);
    if (valid && page && page->view == pending->view && page->serial() == pending->document
        && pending->field && pending->field == page->passkeyFieldTicket())
        finish(pending->id, assertion);
    else
        finish(pending->id, "");
    clear();
}

void Passkeys::clear()
{
    explicit_bzero(assertion.data(), assertion.size());
    assertion.clear();
    pending.reset();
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
    clear();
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
    auto pendingLoad = deferred.extract(page.view);
    if (enabled.erase(page.view) && enabled.empty()) {
        ++revision;
        attaching = false;
        attached = false;
        activate();
    }
    if (!pendingLoad.empty() && !owner.stopping && page.browser && !page.closing)
        load(page, pendingLoad.mapped());
}

void Passkeys::OnRenderProcessTerminated(CefRefPtr<CefBrowser>, TerminationStatus, int, const CefString&)
{
    dismiss();
    ready = attached = false;
    // Recover for existing tabs too. Do not repeatedly relaunch a broken
    // extension, and never replay a previous credential request.
    auto now = std::chrono::steady_clock::now();
    if (bridge && !owner.stopping && !enabled.empty() && now >= nextRecovery) {
        nextRecovery = now + std::chrono::minutes(1);
        attempts = 0;
        ++revision;
        attaching = CefPostDelayedTask(TID_UI, base::BindOnce(&Passkeys::resumeLoads, this, revision), 2500);
        if (attaching && CefPostTask(TID_UI, base::BindOnce(&Passkeys::loadExtension, this)))
            return;
    }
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
    attached = false;
    resumeLoads(++revision);
    ready = false;
    bridge = nullptr;
    owner.closed(0);
}
