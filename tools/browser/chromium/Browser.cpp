#include "Browser.h"
#include "include/cef_app.h"
#include "include/cef_request_context.h"
#include <algorithm>
#include <string.h>
#include <sys/socket.h>

void Browser::post(Json data, int fd)
{
    post(std::move(data), std::span<const int>(&fd, fd >= 0));
}

void Browser::post(Json data, std::span<const int> files)
{
    if (stopping)
        return;
    auto packet = data.dump(-1, ' ', false, Json::error_handler_t::replace);
    if (options.event(options.context, packet.data(), packet.size(), files.empty() ? nullptr : files.data(), files.size()))
        ::shutdown(options.command_fd, SHUT_RD);
    auto& type = data.at("type");
    if (type == "view_offer_login" || type == "view_otp_image" || type == "view_login_field" || type == "view_ask_passwords") {
        explicit_bzero(packet.data(), packet.size());
        for (auto& value : data) {
            if (auto* text = value.get_ptr<std::string*>())
                explicit_bzero(text->data(), text->size());
        }
    }
}

void Page::send(const std::string& type, Json data, int fd)
{
    send(type, std::move(data), std::span<const int>(&fd, fd >= 0));
}

void Page::send(const std::string& type, Json data, std::span<const int> files)
{
    if (closing)
        return;
    data["type"] = type;
    data["view"] = view;
    data["id"] = id;
    owner.post(std::move(data), files);
}

void Page::openTab(const std::string& url, bool active)
{
    if (url.size() <= 8192 && (url.starts_with("https://") || url.starts_with("http://")))
        send("app_open_url_in_new_tab", { { "url", url }, { "activate_tab", active ? 0 : 1 }, { "source_view_id", view } });
}

bool Page::OnBeforePopup(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, int, const CefString& url, const CefString&,
    CefLifeSpanHandler::WindowOpenDisposition disposition, bool gesture, const CefPopupFeatures&, CefWindowInfo&,
    CefRefPtr<CefClient>&, CefBrowserSettings&, CefRefPtr<CefDictionaryValue>&, bool*)
{
    if (gesture && url.length() <= 8192)
        openTab(url.ToString(), disposition != CEF_WOD_NEW_BACKGROUND_TAB);
    return true;
}

void Page::close()
{
    if (!closing && browser) {
        closing = true;
        shutdownPolicy();
        browser->GetHost()->CloseBrowser(true);
    }
}

bool Page::DoClose(CefRefPtr<CefBrowser>)
{
    // A script can close the last window. Keep its downloads running
    // until Browser has asked the person and sent the final close.
    if (closing || !transferring())
        return false;
    send("view_close");
    return true;
}

void Page::OnBeforeClose(CefRefPtr<CefBrowser>)
{
    if (!closing)
        send("view_close");
    closing = true;
    shutdownPolicy();
    owner.passkeys->forget(*this);
    endUploads();
    endLifecycle();
    endTheme();
    closeAccounts();
    resetDocument();
    stopDownloads();
    browser = nullptr;
    owner.closed(view);
}

void Browser::closed(uint64_t view)
{
    pages.erase(view);
    if (stopping && pages.empty() && !passkeys->running())
        CefQuitMessageLoop();
}

void Browser::shutdown()
{
    if (stopping)
        return;
    stopping = true;
    passkeys->shutdown();
    if (pages.empty() && !passkeys->running()) {
        CefQuitMessageLoop();
        return;
    }
    // OnBeforeClose removes a tab, including when CloseBrowser completes
    // synchronously. Keep a reference across the call.
    auto live = pages;
    for (auto& [_, page] : live)
        page->close();
}

static int frameRate(const Json& cmd)
{
    return int(std::clamp(cmd.value("hz", 60.), 10., 60.));
}

void Page::start(const Json& cmd)
{
    resize(cmd);
    CefWindowInfo window;
    window.SetAsWindowless(0);
    if (owner.options.modifier_count) {
        if (!enableGpu()) {
            owner.closed(view);
            return;
        }
        window.shared_texture_enabled = true;
    }
    owner.passkeys->settings(*this, cmd);
    CefBrowserSettings settings;
    settings.background_color = CefColorSetARGB(255, 255, 255, 255);
    settings.windowless_frame_rate = frameRate(cmd);
    auto info = CefDictionaryValue::Create();
    info->SetBool("input_context", !owner.options.private_session && !getenv("OLO_BROWSER_MASK_FIELDS"));
    info->SetBool("spelling", owner.options.spelling && info->GetBool("input_context"));
    browser = CefBrowserHost::CreateBrowserSync(window, this, "about:blank", settings, info, nullptr);
    if (!browser) {
        owner.passkeys->forget(*this);
        send("view_web_content_crashed");
        owner.closed(view);
        return;
    }
    setVisible(cmd.at("visible"));
    browser->GetHost()->SetFocus(visible);
    theme();
    monitorLifecycle();
    startAccounts(cmd);
    opened(cmd);
}

void Page::command(const std::string& type, const Json& cmd)
{
    if (closing || !browser)
        return;
    if (type == "account_settings")
        owner.passkeys->settings(*this, cmd);
    if (type == "passwords") {
        owner.passkeys->answer(*this, cmd);
        return;
    }
    if (type == "transfer" || (type == "visibility" && !cmd.at("visible").get<bool>())) {
        cancelPicker();
        owner.passkeys->cancel(*this);
    }
    if (type == "navigate" || type == "reload" || type == "back" || type == "forward" || type == "check_close")
        cancelPicker();
    if (type == "check_close" || (type == "visibility" && cmd.at("visible").get<bool>()))
        wake();
    if (type == "destroy") {
        close();
    } else if (type == "transfer") {
        id["window"] = cmd.at("window");
        state();
    } else if (type == "resize") {
        resize(cmd);
    } else if (type == "display") {
        browser->GetHost()->SetWindowlessFrameRate(frameRate(cmd));
    } else if (type == "visibility") {
        setVisible(cmd.at("visible"));
    } else if (type == "document_query") {
        document(cmd);
    } else if (type == "lifecycle") {
        lifecycle(cmd);
    } else if (!accountCommand(type, cmd) && !policy(type, cmd)) {
        if (!input(type, cmd) && !navigate(type, cmd))
            return;
        if (type == "navigate" || type == "back" || type == "forward" || type == "reload" || type == "stop"
            || (type == "pointer" && (cmd.at("kind") == 0 || cmd.at("kind") == 1 || cmd.at("kind") == 5)))
            send("view_release_input", { { "input_id", cmd.at("request") } });
    }
}

void Browser::command(const Json& cmd, std::span<const int> files)
{
    auto& type = cmd.at("type").get_ref<const std::string&>();
    if (type == "open") {
        auto view = ++nextView;
        CefRefPtr<Page> page = new Page(*this, view, cmd.at("id"));
        pages.emplace(view, page);
        page->start(cmd);
    } else if (type == "release") {
        auto lease = cmd.at("lease").get<uint64_t>();
        for (const auto& [_, page] : pages) {
            if (page->releaseFrame(lease))
                break;
        }
    } else if (type == "theme_sites") {
        for (const auto& site : cmd.at("hosts"))
            pendingSites.insert(site.get<std::string>());
    } else if (type == "theme") {
        dark = cmd.at("dark");
        forceDark = cmd.at("force_dark");
        exceptions.swap(pendingSites);
        pendingSites.clear();
        // A new renderer can run the page's first matchMedia query before
        // its emulation command arrives. Start it in this profile's mode.
        auto scheme = dark ? CEF_COLOR_VARIANT_DARK : CEF_COLOR_VARIANT_LIGHT;
        auto context = CefRequestContext::GetGlobalContext();
        if (context && context->GetChromeColorSchemeMode() != scheme)
            context->SetChromeColorScheme(scheme, 0);
        for (const auto& [_, page] : pages)
            page->theme();
    } else if (type == "download_path" || type == "pause" || type == "resume" || type == "cancel") {
        for (const auto& [_, page] : pages) {
            if (page->download(type, cmd))
                break;
        }
    } else if (type == "checked" || type == "guessed") {
        for (const auto& [_, page] : pages) {
            if (page->spellingReply(cmd))
                break;
        }
    } else if (type == "processes") {
        post({ { "type", "processes" }, { "members", Json::array() }, { "more", false } });
    } else if (cmd.contains("id")) {
        auto view = cmd.at("view").get<uint64_t>();
        auto it = view ? pages.find(view) : std::find_if(pages.begin(), pages.end(),
            [&](const auto& pair) { return pair.second->id == cmd.at("id"); });
        if (it != pages.end() && it->second->id == cmd.at("id")) {
            auto page = it->second;
            if (type == "files" && view && !page->closing)
                page->selectedFiles(cmd, files);
            else if (type == "print" && !page->closing)
                page->print(cmd, files.size() == 1 ? files.front() : -1);
            else
                page->command(type, cmd);
        }
    }
}
