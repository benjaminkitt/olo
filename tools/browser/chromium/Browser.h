#pragma once

#include "Engine.h"
#include "include/base/cef_callback.h"
#include "include/cef_client.h"
#include <map>
#include <nlohmann/json.hpp>
#include <set>
#include <span>

using Json = nlohmann::json;

#include "Accounts.h"
#include "Document.h"
#include "Downloads.h"
#include "Lifecycle.h"
#include "Navigation.h"
#include "Passkeys.h"
#include "Policy.h"
#include "Render.h"
#include "Spelling.h"
#include "Theme.h"
#include "Uploads.h"

class Page;

// One CEF UI thread owns a profile. Olo addresses its tabs by identity
// until it receives the view number in the first state update.
class Browser {
public:
    explicit Browser(const OloLaunch& launch)
        : options(launch)
        , dark(launch.dark)
    {
    }

    void command(const Json&, std::span<const int> files = {});
    void post(Json, int fd = -1);
    void post(Json, std::span<const int>);
    void shutdown();
    void closed(uint64_t view);
    const OloLaunch& options;
    CefRefPtr<Passkeys> passkeys = new Passkeys(*this);
    bool dark;
    bool forceDark = false;
    // Keep the verified EGL context alive until the first page takes it.
    std::unique_ptr<GpuFrames> firstFrames;
    std::set<std::string> exceptions;

private:
    friend class Passkeys;
    std::set<std::string> pendingSites;
    std::map<uint64_t, CefRefPtr<Page>> pages;
    uint64_t nextView = 0;
    bool stopping = false;
};

class Page final : public CefClient, public CefLifeSpanHandler, public Navigation, public Render, public Policy, public Document, public Downloads, public Accounts, public Lifecycle, public Spelling, public Theme, public Uploads {
public:
    Page(Browser& owner, uint64_t view, const Json& id)
        : owner(owner)
        , view(view)
        , id(id)
    {
    }
    void start(const Json&);
    void command(const std::string&, const Json&);
    void send(const std::string& type, Json data = Json::object(), int fd = -1);
    void send(const std::string& type, Json data, std::span<const int>);
    void openTab(const std::string& url, bool active = true);
    void close();
    bool input(const std::string&, const Json&);
    void print(const Json&, int printFd);
    CefRefPtr<CefPrintHandler> GetPrintHandler() override;

    CefRefPtr<CefAccessibilityHandler> GetAccessibilityHandler() override { return this; }
    CefRefPtr<CefRenderHandler> GetRenderHandler() override { return this; }
    CefRefPtr<CefLifeSpanHandler> GetLifeSpanHandler() override { return this; }
    CefRefPtr<CefLoadHandler> GetLoadHandler() override { return this; }
    CefRefPtr<CefDisplayHandler> GetDisplayHandler() override { return this; }
    CefRefPtr<CefFindHandler> GetFindHandler() override { return this; }
    CefRefPtr<CefRequestHandler> GetRequestHandler() override { return this; }
    CefRefPtr<CefJSDialogHandler> GetJSDialogHandler() override { return this; }
    CefRefPtr<CefContextMenuHandler> GetContextMenuHandler() override { return this; }
    CefRefPtr<CefPermissionHandler> GetPermissionHandler() override { return this; }
    CefRefPtr<CefDialogHandler> GetDialogHandler() override { return this; }
    CefRefPtr<CefFrameHandler> GetFrameHandler() override { return this; }
    CefRefPtr<CefDownloadHandler> GetDownloadHandler() override { return this; }
    bool OnBeforePopup(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, int, const CefString&, const CefString&,
        CefLifeSpanHandler::WindowOpenDisposition, bool, const CefPopupFeatures&, CefWindowInfo&, CefRefPtr<CefClient>&,
        CefBrowserSettings&, CefRefPtr<CefDictionaryValue>&, bool*) override;
    bool DoClose(CefRefPtr<CefBrowser>) override;
    void OnBeforeClose(CefRefPtr<CefBrowser>) override;
    void OnTextSelectionChanged(CefRefPtr<CefBrowser>, const CefString&, const CefRange&) override;
    void OnImeCompositionRangeChanged(CefRefPtr<CefBrowser>, const CefRange&, const CefRenderHandler::RectList&) override;
    bool OnProcessMessageReceived(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, CefProcessId, CefRefPtr<CefProcessMessage>) override;

    Browser& owner;
    const uint64_t view;
    Json id;
    CefRefPtr<CefBrowser> browser;
    bool visible = false;
    bool closing = false;
    bool editing = false;
    bool sensitive = false;
    std::string selection;
    uint64_t pasteRequest = 0;
    int wheelPhase = 0;
    CefRange selectionRange = CefRange::InvalidRange();
    CefRange compositionRange = CefRange::InvalidRange();
    Json caret;
    Json surrounding;
    std::set<uint64_t> inputRequests;
    void releaseInputs();

private:
    CefRefPtr<CefPrintHandler> printer;
    IMPLEMENT_REFCOUNTING(Page);
};
