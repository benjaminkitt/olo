#pragma once

#include "include/cef_download_handler.h"
#include <cstdint>
#include <map>
#include <nlohmann/json.hpp>
#include <string>

using Json = nlohmann::json;

class Downloads : public CefDownloadHandler {
public:
    Downloads();
    ~Downloads() override;
    bool download(const std::string& type, const Json& command);
    bool transferring() const;
    void stopDownloads();

    bool CanDownload(CefRefPtr<CefBrowser>, const CefString&, const CefString&) override;
    bool OnBeforeDownload(CefRefPtr<CefBrowser>, CefRefPtr<CefDownloadItem>, const CefString&, CefRefPtr<CefBeforeDownloadCallback>) override;
    void OnDownloadUpdated(CefRefPtr<CefBrowser>, CefRefPtr<CefDownloadItem>, CefRefPtr<CefDownloadItemCallback>) override;

private:
    struct Target;
    struct Transfer;
    std::map<uint32_t, Transfer> transfers;
    std::map<uint32_t, CefRefPtr<CefDownloadItemCallback>> earlyControls;

    void onDisk(uint32_t key, CefRefPtr<Target>, bool publish);
    void onResult(uint32_t key, CefRefPtr<Target>, bool publish, bool ok);
    void finish(uint32_t key, int status);
};
