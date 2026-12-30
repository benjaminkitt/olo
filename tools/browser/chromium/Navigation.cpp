#include "Browser.h"
#include "include/base/cef_bind.h"
#include "include/cef_devtools_message_observer.h"
#include "include/cef_image.h"
#include "include/cef_parser.h"
#include "include/wrapper/cef_closure_task.h"
#include <algorithm>
#include <cerrno>
#include <charconv>
#include <cmath>
#include <cstring>
#include <sys/stat.h>
#include <utility>

Page& Navigation::page()
{
    return *static_cast<Page*>(this);
}

static bool canSave(const std::string& url)
{
    if (url.size() > 2048 || url.find_first_of("?#") != std::string::npos
        || !(url.starts_with("https://") || url.starts_with("http://") || url.starts_with("file:///")))
        return false;
    CefURLParts parts;
    return CefParseURL(url, parts) && !parts.username.length && !parts.password.length;
}

class Navigation::Snapshot final : public CefNavigationEntryVisitor {
public:
    bool Visit(CefRefPtr<CefNavigationEntry> item, bool selected, int index, int) override
    {
        if (selected)
            at = index;
        auto& entry = entries.emplace_back();
        if (item->IsValid() && !item->HasPostData()) {
            auto url = item->GetURL().ToString();
            if (canSave(url))
                entry.url = std::move(url);
        }
        return true;
    }

    std::vector<Entry> entries;
    size_t at = 0;
    IMPLEMENT_REFCOUNTING(Snapshot);
};

void Navigation::refreshHistory()
{
    // CEF visits the entries synchronously on its UI thread. Keep the
    // position of each live entry, including repeated visits to one URL.
    CefRefPtr<Snapshot> snapshot = new Snapshot;
    page().browser->GetHost()->GetNavigationEntries(snapshot, false);
    auto& live = snapshot->entries;
    if (live.empty())
        return;
    if (restoring_) {
        // Older live entries can include form submissions. Never turn one
        // into a GET when crossing into the saved part of the history.
        auto unsaved = [](const Entry& entry) { return entry.url.empty(); };
        begin_ = *restoring_ - std::count_if(entries_.begin(), entries_.begin() + *restoring_, unsaved);
        std::erase_if(entries_, unsaved);
        first_ = snapshot->at;
        end_ = begin_ + 1;
        restoreScroll_ = true;
        restoring_.reset();
    } else if (entries_.empty() || snapshot->at < first_) {
        // Exclude the initial about:blank used to create the windowless view.
        first_ = entries_.empty() ? snapshot->at : 0;
        begin_ = 0;
        end_ = 0;
    }
    at_ = begin_ + snapshot->at - first_;
    size_t end = begin_ + live.size() - first_;
    if (end != end_) {
        entries_.resize(end);
        end_ = end;
    }
    for (size_t i = first_; i < live.size(); ++i) {
        auto& saved = entries_[begin_ + i - first_];
        if (saved.url != live[i].url)
            saved = std::move(live[i]);
    }
    if (error_ != ERR_NONE && address_.starts_with("file:"))
        entries_[at_].url.clear();
    sendHistory();
}

void Navigation::sendHistory()
{
    Json entries = Json::array();
    size_t start = at_ > 15 ? at_ - 15 : 0;
    for (size_t i = start; i < entries_.size() && i < start + 24; ++i) {
        const auto& entry = entries_[i];
        Json item { { "x", entry.x }, { "y", entry.y } };
        if (!entry.url.empty())
            item["url"] = entry.url;
        entries.push_back(std::move(item));
    }
    page().send("history", { { "at", at_ - start }, { "entries", std::move(entries) } });
}

void Navigation::scrolled(double x, double y)
{
    if (restoreScroll_ || entries_.empty() || entries_[at_].url.empty() || !std::isfinite(x) || !std::isfinite(y))
        return;
    auto& entry = entries_[at_];
    int left = std::clamp(x, 0., double(INT32_MAX));
    int top = std::clamp(y, 0., double(INT32_MAX));
    if (entry.x == left && entry.y == top)
        return;
    entry.x = left;
    entry.y = top;
    if (!scrollPending_)
        scrollPending_ = CefPostDelayedTask(TID_UI, base::BindOnce(&Navigation::flushScroll, this), 250);
}

void Navigation::flushScroll()
{
    scrollPending_ = false;
    if (page().browser)
        sendHistory();
}

bool Navigation::busy() const
{
    return !serial_ || loading_ || error_ != ERR_NONE || camera_ || microphone_
        || std::ranges::any_of(players_, [](const auto& entry) { return entry.second.playing; });
}

void Navigation::state()
{
    auto& p = page();
    if (!p.browser || p.closing)
        return;
    auto host = p.browser->GetHost();
    bool muted = host->IsAudioMuted();
    Json data {
        { "document_space", p.view }, { "document_serial", serial_ },
        { "url", address_ }, { "title", title_ }, { "loading", loading_ },
        { "back", at_ > 0 }, { "forward", at_ + 1 < entries_.size() },
        { "error_document", error_ != ERR_NONE }, { "certificate_error", certificate_ },
        { "missing_local_file", missingFile_ },
        { "zoom", std::pow(1.2, host->GetZoomLevel()) },
        { "playing", !muted && playingAudio() }, { "muted", muted },
        { "camera", camera_ }, { "microphone", microphone_ }, { "location", false },
        { "editing", p.editing }, { "sensitive", p.sensitive }, { "caret", p.caret }, { "surrounding", p.surrounding },
        { "crashed", false }, { "memory_limit", false }, { "renderer", 0 },
        { "blocked", 0 }, { "permissions", Json::array() },
    };
    p.shieldState(data);
    p.send("state", std::move(data));
}

void Navigation::commit(const std::string& url, cef_errorcode_t error)
{
    auto& p = page();
    if (!p.browser || p.closing || p.checking_close() || (!serial_ && url == "about:blank"))
        return;
    p.wake();
    p.resetDocument();
    p.owner.passkeys->cancel(p);
    ++serial_;
    p.accountCommit(url, error == ERR_NONE);
    // Browser clears the tab icon on view_top_level_navigation_commit.
    iconUrl_.clear();
    iconPending_ = hasIcon_ = false;
    address_ = url;
    title_.clear();
    query_.clear();
    error_ = error;
    missingFile_ = false;
    if (error == ERR_FILE_NOT_FOUND && url.starts_with("file:///") && url.size() <= 8192)
        CefPostTask(TID_FILE_USER_VISIBLE, base::BindOnce(&Navigation::checkFile, this, serial_, url));
    certificate_ = nullptr;
    if (error <= ERR_CERT_COMMON_NAME_INVALID && error > ERR_CERT_END) {
        CefURLParts parts;
        if (CefParseURL(url, parts)) {
            auto origin = CefString(&parts.origin).ToString();
            if (origin.ends_with('/'))
                origin.pop_back();
            const char* reason = error == ERR_CERT_COMMON_NAME_INVALID ? "name" : error == ERR_CERT_AUTHORITY_INVALID ? "issuer" : "invalid";
            certificate_ = { { "origin", origin }, { "reason", reason } };
        }
    }
    p.editing = p.sensitive = false;
    p.caret = nullptr;
    p.surrounding = nullptr;
    p.releaseInputs();
    p.selection.clear();
    p.selectionRange = p.compositionRange = CefRange::InvalidRange();
    p.wheelPhase = 0;
    p.pasteRequest = 0;
    players_.clear();
    mediaFrame_.clear();
    visited_ = false;
    committed_ = true;
    restoreScroll_ = false;
    p.send("view_load_start");
    p.theme(true);
    refreshHistory();
    state();
    p.send("view_top_level_navigation_commit");
}

// Chromium reports ERR_FILE_NOT_FOUND for any stat failure, including
// a symlink loop. Confirm ENOENT on the file thread before naming the file
// as missing. Decode the path as bytes so non-UTF-8 file names survive.
void Navigation::checkFile(uint64_t serial, std::string url)
{
    CefURLParts parts;
    if (!CefParseURL(url, parts))
        return;
    auto path = CefString(&parts.path).ToString();
    size_t out = 0;
    for (size_t i = 0; i < path.size(); ++i) {
        if (path[i] != '%') {
            path[out++] = path[i];
            continue;
        }
        unsigned byte = 0;
        auto digits = path.data() + i + 1;
        if (i + 2 >= path.size() || std::from_chars(digits, digits + 2, byte, 16).ptr != digits + 2 || !byte || byte == '/')
            return;
        path[out++] = static_cast<char>(byte);
        i += 2;
    }
    path.resize(out);
    struct stat info;
    if (::stat(path.c_str(), &info) < 0 && errno == ENOENT)
        CefPostTask(TID_UI, base::BindOnce(&Navigation::fileMissing, this, serial, std::move(url)));
}

void Navigation::fileMissing(uint64_t serial, const std::string& url)
{
    if (serial == serial_ && address_ == url) {
        missingFile_ = true;
        state();
    }
}

void Navigation::OnLoadStart(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame, cef_transition_type_t)
{
    if (frame->IsMain())
        commit(frame->GetURL().ToString(), ERR_NONE);
}

void Navigation::OnLoadError(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame, cef_errorcode_t error,
    const CefString&, const CefString& url)
{
    // Stop, a replacement navigation and a download can all abort a request
    // while the old document remains in the tab.
    if (frame->IsMain() && error != ERR_ABORTED)
        commit(url.ToString(), error);
}

void Navigation::OnAddressChange(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame, const CefString& address)
{
    if (!frame->IsMain() || !serial_ || page().checking_close() || address == address_)
        return;
    // A history state change or a fragment preserves the document's identity.
    address_ = address.ToString();
    visited_ = false;
    refreshHistory();
    state();
}

void Navigation::OnLoadingStateChange(CefRefPtr<CefBrowser>, bool loading, bool, bool)
{
    if (page().checking_close()) {
        if (!loading)
            page().close_load_ended();
        return;
    }
    if (!serial_ && !loading)
        return;
    loading_ = loading;
    state();
    if (loading)
        return;
    restoring_.reset();
    if (std::exchange(committed_, false)) {
        page().send("view_load_finish", { { "url", address_ } });
        if (!page().owner.options.private_session && error_ == ERR_NONE && !entries_.empty() && entries_[at_].url == address_) {
            visited_ = true;
            page().send("view_visited_page", { { "url", address_ }, { "title", title_ } });
        }
    }
}

void Navigation::OnTitleChange(CefRefPtr<CefBrowser>, const CefString& title)
{
    if (!serial_ || error_ != ERR_NONE || title == title_)
        return;
    title_ = title.length() <= 4096 ? title.ToString() : CefString(title.c_str(), 4096, false).ToString();
    state();
    if (visited_)
        page().send("view_visited_page_title_change", { { "url", address_ }, { "title", title_ } });
}

class Navigation::Icon final : public CefDownloadImageCallback {
public:
    explicit Icon(Page& owner)
        : page_(&owner)
        , serial_(owner.serial())
        , url_(owner.iconUrl_)
    {
    }

    void OnDownloadImageFinished(const CefString& url, int status, CefRefPtr<CefImage> image) override
    {
        if (page_->closing || serial_ != page_->serial())
            return;
        page_->iconPending_ = false;
        if (url_ != page_->iconUrl_) {
            // Several link changes can arrive during one download. Fetch
            // only the last choice that still belongs to this document.
            page_->requestIcon();
            return;
        }
        page_->showIcon(url == url_ && status == 200 ? image : nullptr);
    }

private:
    CefRefPtr<Page> page_;
    uint64_t serial_;
    CefString url_;
    IMPLEMENT_REFCOUNTING(Icon);
};

void Navigation::OnFaviconURLChange(CefRefPtr<CefBrowser>, const std::vector<CefString>& urls)
{
    if (page().closing || error_ != ERR_NONE || !(address_.starts_with("https://") || address_.starts_with("http://")))
        return;
    CefURLParts document;
    if (!CefParseURL(address_, document) || !document.origin.length)
        return;
    CefString selected;
    for (size_t i = 0; i < urls.size() && i < 16; ++i) {
        CefURLParts icon;
        if (urls[i].length() <= 8192 && CefParseURL(urls[i], icon) && !icon.username.length && !icon.password.length
            && (CefString(&icon.scheme) == "https" || CefString(&icon.scheme) == "http")
            && CefString(&icon.origin) == CefString(&document.origin)) {
            selected = urls[i];
            break;
        }
    }
    if (selected == iconUrl_)
        return;
    iconUrl_ = selected;
    requestIcon();
}

void Navigation::requestIcon()
{
    if (iconUrl_.empty()) {
        showIcon(nullptr);
    } else if (!iconPending_) {
        // Use this tab's renderer, favicon policy and profile cache.
        iconPending_ = true;
        page().browser->GetHost()->DownloadImage(iconUrl_, true, 64, false, new Icon(page()));
    }
}

void Navigation::showIcon(CefRefPtr<CefImage> image)
{
    int width = 0, height = 0, size = 0;
    std::vector<uint32_t> pixels;
    auto bitmap = image && !image->IsEmpty()
        ? image->GetAsBitmap(1, CEF_COLOR_TYPE_BGRA_8888, CEF_ALPHA_TYPE_PREMULTIPLIED, width, height)
        : nullptr;
    // CEF bounds the download in DIPs. Higher-density representations can
    // exceed Browser's 64-pixel limit. Center rectangular art in a square.
    if (bitmap && width > 0 && height > 0 && width <= 256 && height <= 256
        && bitmap->GetSize() == width * height * sizeof(uint32_t)) {
        auto bytes = static_cast<const uint8_t*>(bitmap->GetRawData());
        int side = std::max(width, height);
        size = std::min(64, side);
        pixels.resize(size * size);
        for (int y = 0; y < size; ++y) {
            int row = (2 * y + 1) * side / (2 * size) - (side - height) / 2;
            for (int x = 0; x < size; ++x) {
                int col = (2 * x + 1) * side / (2 * size) - (side - width) / 2;
                if (row >= 0 && row < height && col >= 0 && col < width)
                    std::memcpy(&pixels[y * size + x], bytes + (row * width + col) * sizeof(uint32_t), sizeof(uint32_t));
            }
        }
    }
    if (!hasIcon_ && !size)
        return;
    hasIcon_ = size != 0;
    page().send("favicon", { { "width", size }, { "height", size }, { "premultiplied", true }, { "pixels", pixels } });
}

void Navigation::OnStatusMessage(CefRefPtr<CefBrowser>, const CefString& status)
{
    if (status.empty() || status.length() > 8192)
        page().send("view_link_unhover");
    else
        page().send("view_link_hover", { { "url", status.ToString() } });
}

void Navigation::OnFindResult(CefRefPtr<CefBrowser> browser, int request, int count, const CefRect& match, int ordinal, bool done)
{
    if (!done || query_.empty() || page().closing || count < 0 || (count && (ordinal <= 0 || ordinal > count)))
        return;
    // CEF 8900448 passes false for Chromium's scroll_to_match. The returned
    // rectangle is in window points. Scroll once per request in CSS pixels,
    // even if a frame loading later changes the total.
    if (count && !match.IsEmpty() && request != lastFind_) {
        lastFind_ = request;
        CefRect view;
        page().GetViewRect(browser, view);
        auto offset = [](double start, double size, double extent) {
            return start < 0 || start + size > extent ? start + (size - extent) / 2 : 0.;
        };
        double x = offset(match.x, match.width, view.width);
        double y = offset(match.y, match.height, view.height);
        if (x || y) {
            double zoom = std::pow(1.2, browser->GetHost()->GetZoomLevel());
            browser->GetMainFrame()->ExecuteJavaScript("window.scrollBy({left:" + std::to_string(x / zoom)
                + ",top:" + std::to_string(y / zoom) + ",behavior:'instant'})", {}, 0);
        }
    }
    page().send("view_find_in_page", { { "current_match_index", count ? ordinal - 1 : 0 }, { "total_match_count", count } });
}

void Navigation::applyReading(CefRefPtr<CefFrame> frame)
{
    std::string rules;
    if ((reading_ & 3) == 1)
        rules += "font-family:serif!important;";
    if ((reading_ & 3) == 2)
        rules += "font-family:sans-serif!important;";
    if (reading_ & 4)
        rules += "font-size:1.25rem!important;";
    if (reading_ & 8)
        rules += "line-height:1.85!important;";
    // Preserve the site's stylesheets and limit the overrides to prose on screen.
    std::string script = R"JS((() => {
        const sheets = document.adoptedStyleSheets;
        const old = sheets.findIndex(s => s.oloReading);
        if (old >= 0) sheets.splice(old, 1);
    )JS";
    if (!rules.empty()) {
        script += R"JS(
            const sheet = new CSSStyleSheet();
            sheet.oloReading = true;
            sheet.replaceSync('@media screen { :where(p,blockquote,li,dt,dd,figcaption):not([contenteditable]) { )JS"
            + rules + " } }'); sheets.push(sheet);";
    }
    frame->ExecuteJavaScript(script + "})()", {}, 0);
}

void Navigation::OnLoadEnd(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame, int)
{
    if (!serial_ || error_ != ERR_NONE)
        return;
    if (frame->IsMain())
        page().refreshTheme();
    if (reading_)
        applyReading(frame);
    if (frame->IsMain() && std::exchange(restoreScroll_, false)) {
        const auto& entry = entries_[at_];
        if (entry.x || entry.y)
            frame->ExecuteJavaScript("window.scrollTo(" + std::to_string(entry.x) + "," + std::to_string(entry.y) + ")", {}, 0);
    }
}

bool Navigation::playingAudio() const
{
    return std::ranges::any_of(players_, [](const auto& item) { return item.second.audio && item.second.playing; });
}

// Observing Chromium's player events leaves audio on the desktop's output
// device. The audio handler would route every sample through Browser.
class Navigation::Playback final : public CefDevToolsMessageObserver {
public:
    void OnDevToolsEvent(CefRefPtr<CefBrowser> browser, const CefString& method, const void* params, size_t size) override
    {
        bool tracks = method == "Media.playerPropertiesChanged";
        bool errors = method == "Media.playerErrorsRaised";
        if ((!tracks && !errors && method != "Media.playerEventsAdded") || !params || size > 256 * 1024 || !browser->IsValid())
            return;
        auto bytes = static_cast<const char*>(params);
        auto message = Json::parse(bytes, bytes + size, nullptr, false);
        if (!message.is_object() || !message["playerId"].is_string())
            return;
        const auto& updates = message[tracks ? "properties" : errors ? "errors" : "events"];
        if (!updates.is_array() || updates.empty())
            return;
        auto client = browser->GetHost()->GetClient();
        if (!client)
            return;
        auto* page = static_cast<Page*>(client.get());
        auto id = message["playerId"].get<std::string>();
        bool playing = page->playingAudio();
        for (const auto& event : updates) {
            if (errors) {
                page->players_.erase(id);
                break;
            }
            if (!event.contains("value") || !event["value"].is_string())
                continue;
            if (tracks) {
                // kPlay can precede the track list, including on a silent video.
                if (event.contains("name") && (event["name"] == "kAudioTracks" || event["name"] == "kAudioDecoderName"))
                    page->players_[id].audio = event["value"] != "[]";
                continue;
            }
            auto value = Json::parse(event["value"].get_ref<const std::string&>(), nullptr, false);
            if (!value.is_object())
                continue;
            const auto& name = value["event"];
            if (name == "kPlay")
                page->players_[id].playing = true;
            else if (name == "kPause" || name == "kEnded")
                page->players_[id].playing = false;
            else if (name == "kWebMediaPlayerDestroyed")
                page->players_.erase(id);
        }
        if (playing != page->playingAudio())
            page->state();
    }

    IMPLEMENT_REFCOUNTING(Playback);
};

void Navigation::OnFullscreenModeChange(CefRefPtr<CefBrowser>, bool fullscreen)
{
    page().send(fullscreen ? "view_fullscreen_window" : "view_exit_fullscreen_window");
}

void Navigation::OnMediaAccessChange(CefRefPtr<CefBrowser>, bool video, bool audio)
{
    camera_ = video;
    microphone_ = audio;
    state();
}

void Navigation::media_menu(CefRefPtr<CefFrame> frame, CefRefPtr<CefContextMenuParams> params, Json& data)
{
    mediaFrame_.clear();
    auto type = params->GetMediaType();
    if (type != CM_MEDIATYPE_AUDIO && type != CM_MEDIATYPE_VIDEO)
        return;
    mediaFrame_ = frame->GetIdentifier();
    mediaPoint_ = CefPoint(params->GetXCoord(), params->GetYCoord());
    auto flags = params->GetMediaStateFlags();
    data["media"] = {
        { "video", type == CM_MEDIATYPE_VIDEO }, { "playing", !(flags & CM_MEDIAFLAG_PAUSED) },
        { "muted", bool(flags & CM_MEDIAFLAG_MUTED) }, { "looped", bool(flags & CM_MEDIAFLAG_LOOP) },
        { "can_pop_out", false }, { "in_window", false }, { "subtitles", Json::array() }, { "showing_subtitles", 0 },
    };
}

void Navigation::controlMedia(const std::string& type, const Json& command)
{
    if (mediaFrame_.empty())
        return;
    auto frame = page().browser->GetFrameByIdentifier(mediaFrame_);
    if (!frame || !frame->IsValid())
        return;
    std::string action;
    if (type == "playback_rate") {
        double rate = command.value("rate", 1.);
        if (rate >= 0.25 && rate <= 4.)
            action = "m.playbackRate=" + std::to_string(rate);
    } else {
        switch (command.value("control", -1)) {
        case 0: action = "m.paused ? m.play() : m.pause()"; break;
        case 1: action = "m.muted=!m.muted"; break;
        case 2: action = "m.controls=!m.controls"; break;
        case 3: action = "m.loop=!m.loop"; break;
        case 6: action = "m.requestFullscreen()"; break;
        default: return;
        }
    }
    double zoom = std::pow(1.2, page().browser->GetHost()->GetZoomLevel());
    std::string point = std::to_string(mediaPoint_.x / zoom) + "," + std::to_string(mediaPoint_.y / zoom);
    frame->ExecuteJavaScript("(() => {const m=document.elementFromPoint(" + point
            + "); if (m instanceof HTMLMediaElement) {" + action + "}})()", {}, 0);
}

void Navigation::load(const std::string& url)
{
    page().allow_file(url);
    page().owner.passkeys->load(page(), url);
}

void Navigation::opened(const Json& command)
{
    auto host = page().browser->GetHost();
    mediaEvents_ = host->AddDevToolsMessageObserver(new Playback);
    host->ExecuteDevToolsMethod(0, "Media.enable", nullptr);
    reading_ = command.value("reading", 0);
    auto url = command.at("url").get<std::string>();
    auto at = command.value("at", size_t(0));
    if (auto it = command.find("entries"); it != command.end() && it->is_array() && it->size() <= 32 && at < it->size()) {
        for (const auto& item : *it) {
            if (!item.contains("url") || !item["url"].is_string())
                break;
            auto saved = item["url"].get<std::string>();
            if (!canSave(saved))
                break;
            entries_.push_back({ std::move(saved), item.value("x", 0), item.value("y", 0) });
        }
        if (entries_.size() == it->size() && entries_[at].url == url)
            restoring_ = at_ = at;
        else
            entries_.clear();
    }
    state();
    page().afterTheme(base::BindOnce(&Navigation::load, this, std::move(url)));
}

bool Navigation::navigate(const std::string& type, const Json& command)
{
    auto browser = page().browser;
    auto host = browser->GetHost();
    if (type == "navigate" || type == "stop" || type == "back" || type == "forward") {
        page().cancelFirstLoad();
        page().owner.passkeys->stop(page());
    }
    if (type == "navigate") {
        restoring_.reset();
        load(command.at("url").get<std::string>());
    } else if (type == "back" || type == "forward") {
        bool back = type == "back";
        if (back && at_ > begin_)
            browser->GoBack();
        else if (!back && at_ + 1 < end_)
            browser->GoForward();
        else if (back ? at_ > 0 : at_ + 1 < entries_.size()) {
            size_t target = back ? at_ - 1 : at_ + 1;
            if (!entries_[target].url.empty()) {
                restoring_ = target;
                load(entries_[target].url);
            }
        }
    } else if (type == "reload") {
        if (command.value("bypass", false))
            browser->ReloadIgnoreCache();
        else
            browser->Reload();
    } else if (type == "stop") {
        browser->StopLoad();
    } else if (type == "zoom_in" || type == "zoom_out" || type == "reset_zoom") {
        host->Zoom(type == "zoom_in" ? CEF_ZOOM_COMMAND_IN : type == "zoom_out" ? CEF_ZOOM_COMMAND_OUT : CEF_ZOOM_COMMAND_RESET);
        state();
    } else if (type == "reading") {
        reading_ = command.value("reading", 0);
        std::vector<CefString> frames;
        browser->GetFrameIdentifiers(frames);
        for (const auto& id : frames) {
            if (auto frame = browser->GetFrameByIdentifier(id))
                applyReading(frame);
        }
    } else if (type == "find" || type == "end_find" || type == "next" || type == "previous") {
        if (type == "find" || type == "end_find")
            query_ = command.value("query", "");
        if (query_.empty())
            host->StopFinding(true);
        else {
            // CEF passes findNext to Chromium as find_match. A changed query
            // starts its own search. Ask it to select the first result too.
            host->Find(query_, type != "previous", false, true);
        }
    } else if (type == "mute") {
        host->SetAudioMuted(!host->IsAudioMuted());
        state();
    } else if (type == "media_control" || type == "playback_rate") {
        controlMedia(type, command);
    } else if (type == "fullscreen") {
        auto response = command.value("response", "");
        if (response == "deny" || response == "exit")
            host->ExitFullscreen(response == "exit");
    } else {
        return false;
    }
    return true;
}
