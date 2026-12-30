#include "Browser.h"
#include "include/cef_parser.h"
#include "include/wrapper/cef_closure_task.h"
#include <filesystem>
#include <fstream>
#include <sstream>
#include <utility>

namespace {

// Chromium runs beforeunload before OnBeforeBrowse. A data URL reaches
// that callback without a network request. Never let the probe commit.
constexpr char closeProbe[] = "data:,olo-close-check";
constexpr size_t maxAddress = 8192; // olo_browser_engine::MAX_ADDRESS
constexpr char shieldPreference[] = "olo.shield_exceptions";
// The worker loads the signed list once, before CEF starts its IO thread.
std::multimap<std::string, std::string, std::less<>> shieldRules;

std::u16string_view text(const CefString& value)
{
    return { value.c_str(), value.length() };
}

bool local(const CefString& url)
{
    return text(url).starts_with(u"file:///");
}

bool parseWeb(const CefString& url, CefURLParts& parts)
{
    return url.length() <= maxAddress && CefParseURL(url, parts)
        && (CefString(&parts.scheme) == "https" || CefString(&parts.scheme) == "http")
        && parts.host.length && !parts.username.length && !parts.password.length;
}

bool web(const CefString& url)
{
    CefURLParts parts;
    return parseWeb(url, parts);
}

std::string siteOrigin(const CefString& url, std::string* host = nullptr)
{
    CefURLParts parts;
    if (!parseWeb(url, parts))
        return {};
    auto origin = CefString(&parts.origin).ToString();
    if (origin.ends_with('/'))
        origin.pop_back();
    if (origin.size() > 270)
        return {};
    if (host)
        *host = CefString(&parts.host).ToString();
    return origin;
}

bool matchesRule(std::string_view host, const CefURLParts& parts)
{
    while (!host.empty()) {
        auto [it, end] = shieldRules.equal_range(host);
        for (; it != end; ++it) {
            auto& prefix = it->second;
            if (prefix.empty())
                return true;
            auto path = CefString(&parts.path).ToString();
            // The caret after a path matches a separator or the end.
            if (path.starts_with(prefix) && (path.size() == prefix.size()
                || std::string_view("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-.%").find(path[prefix.size()]) == std::string_view::npos))
                return true;
        }
        auto dot = host.find('.');
        if (dot == std::string_view::npos)
            break;
        host.remove_prefix(dot + 1);
    }
    return false;
}

bool shieldOn(CefRefPtr<CefRequestContext> context, const std::string& host)
{
    auto value = context->GetPreference(shieldPreference);
    auto exceptions = value ? value->GetDictionary() : nullptr;
    return !exceptions || !exceptions->GetBool(host);
}

}

bool Policy::loadShield(const char* bin)
{
    auto path = std::filesystem::path(bin).parent_path() / "share/Browser/Shield.txt";
    std::ifstream file(path);
    std::string bytes(64 * 1024 + 1, 0);
    file.read(bytes.data(), bytes.size());
    if (file.bad() || !file.eof())
        return false;
    bytes.resize(file.gcount());
    std::istringstream lines(std::move(bytes));
    constexpr std::string_view suffix = "^$third-party";
    for (std::string line; std::getline(lines, line);) {
        if (line.ends_with('\r'))
            line.pop_back();
        if (line.empty() || line.starts_with('!'))
            continue;
        if (!line.starts_with("||") || !line.ends_with(suffix))
            return false;
        line.resize(line.size() - suffix.size());
        auto slash = line.find('/');
        auto host = line.substr(2, slash - 2);
        if (host.empty() || host.find_first_not_of("abcdefghijklmnopqrstuvwxyz0123456789.-") != std::string::npos)
            return false;
        shieldRules.emplace(std::move(host), slash == std::string::npos ? "" : line.substr(slash));
    }
    return !shieldRules.empty();
}

void Policy::registerShield(CefRawPtr<CefPreferenceRegistrar> registrar)
{
    auto value = CefValue::Create();
    value->SetDictionary(CefDictionaryValue::Create());
    registrar->AddPreference(shieldPreference, value);
}

void Policy::shieldState(Json& data)
{
    auto serial = data.at("document_serial").get<uint64_t>();
    if (shieldSerial != serial) {
        static_cast<Page*>(this)->clearUploads();
        shieldSerial = serial;
        auto context = static_cast<Page*>(this)->browser->GetHost()->GetRequestContext();
        if (!observingShield)
            observingShield = context->AddPreferenceObserver(shieldPreference, this);
        std::string host;
        activeOrigin = data.at("error_document").get<bool>() ? "" : siteOrigin(data.at("url").get<std::string>(), &host);
        bool enabled = host.empty() || !observingShield || shieldOn(context, host);
        std::lock_guard lock(shieldMutex);
        shieldHost = std::move(host);
        shieldEnabled = enabled;
        blocked = 0;
    }
    std::lock_guard lock(shieldMutex);
    data["blocked"] = blocked;
    if (!shieldHost.empty() && observingShield) {
        data["shield_site"] = shieldHost;
        data["shield"] = shieldEnabled;
    }
}

bool Policy::currentSite(const std::string& origin)
{
    auto frame = static_cast<Page*>(this)->browser->GetMainFrame();
    return !origin.empty() && origin == activeOrigin && frame && siteOrigin(frame->GetURL()) == origin;
}

std::string Policy::dropOrigin()
{
    return currentSite(activeOrigin) ? activeOrigin : std::string {};
}

void Policy::setShield(bool enabled)
{
    if (!observingShield || shieldHost.empty() || enabled == shieldEnabled)
        return;
    auto context = static_cast<Page*>(this)->browser->GetHost()->GetRequestContext();
    auto value = context->GetPreference(shieldPreference);
    auto exceptions = value ? value->GetDictionary() : nullptr;
    if (!exceptions || !(enabled ? exceptions->Remove(shieldHost) : exceptions->SetBool(shieldHost, true)))
        return;
    // Change the live policy only when CEF confirms the preference change.
    CefString error;
    context->SetPreference(shieldPreference, value, error);
}

void Policy::OnPreferenceChanged(const CefString&)
{
    auto* page = static_cast<Page*>(this);
    if (page->closing || shieldHost.empty())
        return;
    bool enabled = shieldOn(page->browser->GetHost()->GetRequestContext(), shieldHost);
    {
        std::lock_guard lock(shieldMutex);
        if (shieldEnabled == enabled)
            return;
        shieldEnabled = enabled;
    }
    page->state();
}

bool Policy::blockTracker(CefRefPtr<CefBrowser> browser, CefRefPtr<CefRequest> request, const CefString& url)
{
    if (request->GetResourceType() == RT_MAIN_FRAME)
        return false;
    CefURLParts parts;
    if (!CefParseURL(url, parts))
        return false;
    auto host = CefString(&parts.host).ToString();
    if (host.ends_with('.'))
        host.pop_back();
    if (!matchesRule(host, parts))
        return false;
    // Chromium's cookie site uses the public suffix list. For cross-site
    // frames it may be empty, so also check the top-level host itself.
    std::string firstParty;
    siteOrigin(request->GetFirstPartyForCookies(), &firstParty);
    if (!firstParty.empty() && (host == firstParty || host.ends_with("." + firstParty)))
        return false;
    auto frame = browser->GetMainFrame();
    std::string top;
    if (frame)
        siteOrigin(frame->GetURL(), &top);
    std::lock_guard lock(shieldMutex);
    if (host == top || (!shieldEnabled && top == shieldHost))
        return false;
    if (blocked != UINT32_MAX)
        ++blocked;
    if (!reporting)
        reporting = CefPostTask(TID_UI, base::BindOnce(&Policy::reportBlocked, this));
    return true;
}

void Policy::reportBlocked()
{
    {
        std::lock_guard lock(shieldMutex);
        reporting = false;
    }
    static_cast<Page*>(this)->state();
}

void Policy::clearSite(const std::string& origin)
{
    auto* page = static_cast<Page*>(this);
    if (clearing || !currentSite(origin)) {
        page->send("view_site_data_cleared", { { "origin", origin }, { "success", false } });
        return;
    }
    auto host = page->browser->GetHost();
    auto params = CefDictionaryValue::Create();
    params->SetString("origin", origin);
    // Chromium 158's "all" also clears device-bound sessions across the
    // profile. Only request stores that Chromium filters by site.
    params->SetString("storageTypes", "cookies,file_systems,indexeddb,local_storage,service_workers,cache_storage");
    clearOrigin = origin;
    clearing = host->AddDevToolsMessageObserver(this);
    if (clearing)
        clearId = host->ExecuteDevToolsMethod(0, "Storage.clearDataForOrigin", params);
    if (!clearId)
        siteCleared(false);
}

void Policy::siteCleared(bool success)
{
    clearId = 0;
    clearing = nullptr;
    static_cast<Page*>(this)->send("view_site_data_cleared", { { "origin", std::exchange(clearOrigin, {}) }, { "success", success } });
}

void Policy::OnDevToolsMethodResult(CefRefPtr<CefBrowser>, int id, bool success, const void*, size_t)
{
    if (clearId && clearId == id)
        siteCleared(success);
}

void Policy::OnDevToolsAgentDetached(CefRefPtr<CefBrowser>)
{
    if (clearId)
        siteCleared(false);
}

void Policy::allow_file(const std::string& url)
{
    allowedFile.clear();
    CefURLParts parts;
    if (url.starts_with("file:///") && url.size() <= maxAddress && CefParseURL(url, parts))
        allowedFile = CefString(&parts.spec);
}

bool Policy::OnBeforeBrowse(CefRefPtr<CefBrowser> browser, CefRefPtr<CefFrame> frame, CefRefPtr<CefRequest> request, bool, bool redirect)
{
    static_cast<Page*>(this)->pickerNavigation(frame);
    auto url = request->GetURL();
    auto transition = request->GetTransitionType();
    bool direct = (transition & TT_DIRECT_LOAD_FLAG) && !redirect;
    if (url == closeProbe) {
        if (frame->IsMain() && direct)
            finish_close(true);
        return true;
    }

    bool permitted = false;
    if (frame->IsMain()) {
        finish_close(false);
        permitted = direct && url == allowedFile;
        allowedFile.clear();
    } else if (url == "about:srcdoc" || text(url).starts_with(u"data:") || text(url).starts_with(u"blob:")) {
        return false;
    }

    if (local(url)) {
        if (url.length() > maxAddress || redirect || (transition & TT_IS_REDIRECT_MASK))
            return true;
        // A website cannot choose a file. A history entry already visited
        // in this tab and a local page's own links can return to one.
        bool history = frame->IsMain() && ((transition & TT_FORWARD_BACK_FLAG) || (transition & TT_SOURCE_MASK) == TT_RELOAD);
        if (!permitted && !history && !local(browser->GetMainFrame()->GetURL()))
            return true;
    } else if (url != "about:blank" && !web(url)) {
        return true;
    }
    if (frame->IsMain())
        static_cast<Page*>(this)->accountNavigation(request, redirect);
    return false;
}

bool Policy::OnOpenURLFromTab(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame, const CefString& url, WindowOpenDisposition target, bool gesture)
{
    if (target == CEF_WOD_CURRENT_TAB)
        return !web(url) && !(local(url) && local(frame->GetURL()));
    if (gesture && web(url) && (target == CEF_WOD_NEW_FOREGROUND_TAB || target == CEF_WOD_NEW_BACKGROUND_TAB || target == CEF_WOD_NEW_WINDOW))
        static_cast<Page*>(this)->openTab(url.ToString(), target != CEF_WOD_NEW_BACKGROUND_TAB);
    return true;
}

// This runs on the IO thread. Never consult the page's UI-thread state here.
CefRefPtr<CefResourceRequestHandler> Policy::GetResourceRequestHandler(CefRefPtr<CefBrowser> browser, CefRefPtr<CefFrame>, CefRefPtr<CefRequest> request,
    bool navigation, bool, const CefString& initiator, bool& disableDefault)
{
    auto url = request->GetURL();
    auto value = text(url);
    if (value.starts_with(u"https://") || value.starts_with(u"http://") || value.starts_with(u"wss://") || value.starts_with(u"ws://")) {
        if (!blockTracker(browser, request, url))
            return nullptr;
    } else if (value.starts_with(u"blob:") || (value.starts_with(u"data:") && url != closeProbe))
        return nullptr;
    if (local(url) && (initiator == "file://" || (navigation && request->GetResourceType() == RT_MAIN_FRAME && (initiator.empty() || initiator == "null"))))
        return nullptr;

    // Reject unknown schemes before CEF can ask the desktop to run a handler.
    disableDefault = true;
    return this;
}

Policy::ReturnValue Policy::OnBeforeResourceLoad(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, CefRefPtr<CefRequest>, CefRefPtr<CefCallback>)
{
    return RV_CANCEL;
}

void Policy::finish_close(bool allowed)
{
    if (auto id = std::exchange(closeRequest, 0))
        static_cast<Page*>(this)->send("view_close_preflight_finished", { { "request_id", id }, { "may_close", allowed } });
}

void Policy::close_load_ended()
{
    // Stop can interrupt a check before OnBeforeBrowse runs.
    if (!dialog)
        finish_close(false);
}

void Policy::askBeforeUnload()
{
    awaitingShow = false;
    reply = "answer";
    static_cast<Page*>(this)->send("view_request_before_unload", { { "answer_id", ++answerId }, { "source", std::move(unloadMessage) } });
}

void Policy::expireShow(uint64_t request)
{
    // Browser gives its window 4.5 seconds to come forward. Release a
    // hidden page if the window never became visible for the second check.
    if (awaitingShow && closeRequest == request)
        OnResetDialogState(nullptr);
}

void Policy::shutdownPolicy()
{
    static_cast<Page*>(this)->clearUploads();
    observingShield = nullptr;
    clearing = nullptr;
    OnResetDialogState(nullptr);
}

bool Policy::policy(const std::string& type, const Json& command)
{
    auto* page = static_cast<Page*>(this);
    if (type == "clear_site_data") {
        clearSite(command.at("origin").get<std::string>());
        return true;
    }
    if (type == "set_shield") {
        if (currentSite(command.at("origin").get<std::string>()))
            setShield(command.at("enabled").get<bool>());
        return true;
    }
    if (type == "check_close") {
        auto request = command.at("request").get<uint64_t>();
        if (awaitingShow && page->visible) {
            closeRequest = request;
            askBeforeUnload();
        } else if (dialog || checking_close()) {
            page->send("view_close_preflight_finished", { { "request_id", request }, { "may_close", false } });
        } else {
            closeRequest = request;
            page->browser->GetMainFrame()->LoadURL(closeProbe);
        }
        return true;
    }
    if (type == "replace_spelling") {
        auto& guess = command.at("guess").get_ref<const std::string&>();
        if (!guess.empty() && guess.size() <= 256)
            page->replaceSpelling(guess);
        return true;
    }
    if (!dialog || type != reply)
        return false;
    if (type == "answer" && command.at("request") != answerId)
        return true;
    auto callback = std::move(dialog);
    bool accepted = type == "alert_closed" || command.value("accepted", false);
    CefString input;
    if (type == "prompt_closed") {
        accepted = command.at("response").is_string();
        if (accepted)
            input = command.at("response").get<std::string>();
    }
    // Even a Yes must leave this document live until all tabs agree.
    bool probe = type == "answer" && checking_close();
    if (probe)
        finish_close(accepted);
    callback->Continue(!probe && accepted, input);
    return true;
}

bool Policy::OnJSDialog(CefRefPtr<CefBrowser>, const CefString&, JSDialogType type, const CefString& message, const CefString& initial,
    CefRefPtr<CefJSDialogCallback> callback, bool& suppress)
{
    auto* page = static_cast<Page*>(this);
    // Bound both strings even when JSON must escape every character.
    suppress = page->closing || dialog || checking_close() || message.length() > 4096 || initial.length() > 4096;
    if (suppress)
        return false;
    Json data = { { "message", message.ToString() } };
    dialog = callback;
    if (type == JSDIALOGTYPE_ALERT) {
        reply = "alert_closed";
        page->send("view_request_alert", std::move(data));
    } else if (type == JSDIALOGTYPE_CONFIRM) {
        reply = "confirm_closed";
        page->send("view_request_confirm", std::move(data));
    } else {
        reply = "prompt_closed";
        data["default_value"] = initial.ToString();
        page->send("view_request_prompt", std::move(data));
    }
    return true;
}

bool Policy::OnBeforeUnloadDialog(CefRefPtr<CefBrowser>, const CefString& message, bool, CefRefPtr<CefJSDialogCallback> callback)
{
    auto* page = static_cast<Page*>(this);
    if (page->closing || dialog) {
        callback->Continue(page->closing, {});
        return true;
    }
    // Keep Chromium's question open while Olo brings this tab forward.
    // The next check_close has a new request number for the same draft.
    dialog = callback;
    unloadMessage = message.ToString();
    if (checking_close() && !page->visible) {
        awaitingShow = true;
        reply = {};
        page->send("view_show_for_close", { { "request_id", closeRequest } });
        CefPostDelayedTask(TID_UI, base::BindOnce(&Policy::expireShow, this, closeRequest), 5000);
    } else {
        askBeforeUnload();
    }
    return true;
}

void Policy::OnResetDialogState(CefRefPtr<CefBrowser>)
{
    if (dialog) {
        awaitingShow = false;
        unloadMessage.clear();
        dialog = nullptr;
        finish_close(false);
    }
}

void Policy::OnRenderProcessTerminated(CefRefPtr<CefBrowser>, TerminationStatus, int, const CefString&)
{
    auto& page = *static_cast<Page*>(this);
    page.owner.passkeys->cancel(page);
    page.clearUploads();
    closeRequest = 0;
    allowedFile.clear();
    OnResetDialogState(nullptr);
    page.send("view_web_content_crashed");
}

void Policy::OnBeforeContextMenu(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame, CefRefPtr<CefContextMenuParams> params, CefRefPtr<CefMenuModel> model)
{
    model->Clear();
    auto* page = static_cast<Page*>(this);
    Json data = { { "editable", params->IsEditable() }, { "selected", (params->GetTypeFlags() & CM_TYPEFLAG_SELECTION) != 0 }, { "inspect", false } };
    if (auto link = params->GetLinkUrl(); web(link))
        data["link"] = link.ToString();
    page->media_menu(frame, params, data);
    if (!page->spellingMenu(frame, data))
        page->send("context", std::move(data));
}

bool Policy::OnSelectClientCertificate(CefRefPtr<CefBrowser>, bool, const CefString&, int, const X509CertificateList&, CefRefPtr<CefSelectClientCertificateCallback> callback)
{
    callback->Select(nullptr);
    return true;
}

bool Policy::OnRequestMediaAccessPermission(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, const CefString&, uint32_t, CefRefPtr<CefMediaAccessCallback> callback)
{
    callback->Cancel();
    return true;
}

bool Policy::OnShowPermissionPrompt(CefRefPtr<CefBrowser>, uint64_t, const CefString&, uint32_t, CefRefPtr<CefPermissionPromptCallback> callback)
{
    callback->Continue(CEF_PERMISSION_RESULT_DENY);
    return true;
}
