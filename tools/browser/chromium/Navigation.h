#pragma once

#include "include/cef_context_menu_handler.h"
#include "include/cef_display_handler.h"
#include "include/cef_find_handler.h"
#include "include/cef_load_handler.h"
#include <cstdint>
#include <map>
#include <nlohmann/json.hpp>
#include <optional>
#include <string>
#include <vector>

using Json = nlohmann::json;
class Page;

class Navigation : public CefDisplayHandler, public CefLoadHandler, public CefFindHandler {
public:
    void opened(const Json& command);
    bool navigate(const std::string& type, const Json& command);
    void state();
    bool busy() const;
    uint64_t serial() const { return serial_; }
    void scrolled(double x, double y);
    void media_menu(CefRefPtr<CefFrame>, CefRefPtr<CefContextMenuParams>, Json&);

    void OnLoadingStateChange(CefRefPtr<CefBrowser>, bool loading, bool back, bool forward) override;
    void OnLoadStart(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, cef_transition_type_t) override;
    void OnLoadEnd(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, int status) override;
    void OnLoadError(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, cef_errorcode_t, const CefString&, const CefString& url) override;
    void OnAddressChange(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, const CefString& url) override;
    void OnTitleChange(CefRefPtr<CefBrowser>, const CefString& title) override;
    void OnFaviconURLChange(CefRefPtr<CefBrowser>, const std::vector<CefString>& urls) override;
    void OnStatusMessage(CefRefPtr<CefBrowser>, const CefString&) override;
    void OnFindResult(CefRefPtr<CefBrowser>, int, int count, const CefRect&, int ordinal, bool done) override;
    void OnFullscreenModeChange(CefRefPtr<CefBrowser>, bool fullscreen) override;
    void OnMediaAccessChange(CefRefPtr<CefBrowser>, bool video, bool audio) override;

private:
    struct Entry {
        std::string url;
        int x = 0;
        int y = 0;
    };
    class Snapshot;
    class Playback;
    class Icon;

    Page& page();
    void load(const std::string& url);
    void commit(const std::string& url, cef_errorcode_t error);
    void checkFile(uint64_t serial, std::string url);
    void fileMissing(uint64_t serial, const std::string& url);
    void refreshHistory();
    void sendHistory();
    void flushScroll();
    void requestIcon();
    void showIcon(CefRefPtr<CefImage>);
    bool playingAudio() const;
    void applyReading(CefRefPtr<CefFrame> frame);
    void controlMedia(const std::string& type, const Json& command);

    std::string address_;
    std::string title_;
    std::string query_;
    int lastFind_ = -1;
    uint64_t serial_ = 0;
    bool loading_ = true;
    bool committed_ = false;
    bool visited_ = false;
    bool camera_ = false;
    bool microphone_ = false;
    int reading_ = 0;
    cef_errorcode_t error_ = ERR_NONE;
    bool missingFile_ = false;
    Json certificate_;
    CefString iconUrl_;
    bool iconPending_ = false;
    bool hasIcon_ = false;

    // CEF owns live entries. A restored tab loads saved addresses outside
    // [begin_, end_) only when the person goes Back or Forward to one.
    std::vector<Entry> entries_;
    size_t at_ = 0;
    size_t begin_ = 0;
    size_t end_ = 0;
    size_t first_ = 0;
    std::optional<size_t> restoring_;
    bool scrollPending_ = false;
    bool restoreScroll_ = false;

    CefRefPtr<CefRegistration> mediaEvents_;
    struct Player {
        bool audio = false;
        bool playing = false;
    };
    std::map<std::string, Player> players_;
    CefString mediaFrame_;
    CefPoint mediaPoint_;
};
