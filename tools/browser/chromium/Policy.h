#pragma once

#include "include/cef_context_menu_handler.h"
#include "include/cef_devtools_message_observer.h"
#include "include/cef_jsdialog_handler.h"
#include "include/cef_permission_handler.h"
#include "include/cef_preference.h"
#include "include/cef_request_handler.h"
#include "include/cef_resource_request_handler.h"
#include <mutex>
#include <nlohmann/json.hpp>
#include <string_view>

using Json = nlohmann::json;

class Policy : public CefRequestHandler,
               public CefResourceRequestHandler,
               public CefJSDialogHandler,
               public CefPermissionHandler,
               public CefPreferenceObserver,
               public CefDevToolsMessageObserver,
               public CefContextMenuHandler {
public:
    static bool loadShield(const char* bin);
    static void registerShield(CefRawPtr<CefPreferenceRegistrar>);
    void shieldState(Json& data);
    void shutdownPolicy();
    std::string uploadOrigin();
    bool policy(const std::string& type, const Json& command);
    void allow_file(const std::string& url);
    bool checking_close() const { return closeRequest != 0; }
    void close_load_ended();

    bool OnBeforeBrowse(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, CefRefPtr<CefRequest>, bool, bool) override;
    bool OnOpenURLFromTab(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, const CefString&, WindowOpenDisposition, bool) override;
    CefRefPtr<CefResourceRequestHandler> GetResourceRequestHandler(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, CefRefPtr<CefRequest>, bool, bool, const CefString&, bool&) override;
    ReturnValue OnBeforeResourceLoad(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, CefRefPtr<CefRequest>, CefRefPtr<CefCallback>) override;
    bool OnSelectClientCertificate(CefRefPtr<CefBrowser>, bool, const CefString&, int, const X509CertificateList&, CefRefPtr<CefSelectClientCertificateCallback>) override;
    bool OnRenderProcessUnresponsive(CefRefPtr<CefBrowser>, CefRefPtr<CefUnresponsiveProcessCallback>) override { return true; }
    void OnRenderProcessTerminated(CefRefPtr<CefBrowser>, TerminationStatus, int, const CefString&) override;
    void OnPreferenceChanged(const CefString&) override;
    void OnDevToolsMethodResult(CefRefPtr<CefBrowser>, int, bool, const void*, size_t) override;
    void OnDevToolsAgentDetached(CefRefPtr<CefBrowser>) override;

    bool OnJSDialog(CefRefPtr<CefBrowser>, const CefString&, JSDialogType, const CefString&, const CefString&, CefRefPtr<CefJSDialogCallback>, bool&) override;
    bool OnBeforeUnloadDialog(CefRefPtr<CefBrowser>, const CefString&, bool, CefRefPtr<CefJSDialogCallback>) override;
    void OnResetDialogState(CefRefPtr<CefBrowser>) override;
    bool OnRequestMediaAccessPermission(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, const CefString&, uint32_t, CefRefPtr<CefMediaAccessCallback>) override;
    bool OnShowPermissionPrompt(CefRefPtr<CefBrowser>, uint64_t, const CefString&, uint32_t, CefRefPtr<CefPermissionPromptCallback>) override;
    void OnBeforeContextMenu(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, CefRefPtr<CefContextMenuParams>, CefRefPtr<CefMenuModel>) override;

private:
    void finish_close(bool allowed);
    void askBeforeUnload();
    void expireShow(uint64_t request);
    void clearSite(const std::string& origin);
    void siteCleared(bool success);
    bool currentSite(const std::string& origin);
    void setShield(bool enabled);
    bool blockTracker(CefRefPtr<CefBrowser>, CefRefPtr<CefRequest>, const CefString&);
    void reportBlocked();

    CefString allowedFile;
    uint64_t closeRequest = 0;
    uint64_t answerId = 0;
    bool awaitingShow = false;
    std::string unloadMessage;
    std::string_view reply;
    CefRefPtr<CefJSDialogCallback> dialog;

    CefRefPtr<CefRegistration> clearing;
    int clearId = 0;
    std::string clearOrigin;
    CefRefPtr<CefRegistration> observingShield;
    uint64_t shieldSerial = 0;
    std::string activeOrigin;

    // The IO thread filters requests while the UI thread receives commands.
    std::mutex shieldMutex;
    std::string shieldHost;
    bool shieldEnabled = true;
    uint32_t blocked = 0;
    bool reporting = false;
};
