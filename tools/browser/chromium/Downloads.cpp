#include "Browser.h"
#include "include/cef_parser.h"
#include "include/wrapper/cef_closure_task.h"
#include "include/wrapper/cef_helpers.h"
#include <algorithm>
#include <atomic>
#include <cerrno>
#include <cstdio>
#include <fcntl.h>
#include <filesystem>
#include <sys/random.h>
#include <sys/stat.h>
#include <unistd.h>

namespace {

// All pages in one worker share the CEF UI thread and Olo's command channel.
uint64_t nextTransfer = 0;
constexpr size_t maxTransfers = 4;
enum Status { Receiving, Paused, Complete, Cancelled, Failed };

std::string suggestion(const CefString& suggested)
{
    // Browser supplies a translated default when the suggestion is empty.
    if (suggested.length() > 255)
        return {};
    auto name = suggested.ToString16();
    for (auto& ch : name) {
        if (ch < 0x20 || (ch >= 0x7f && ch <= 0x9f) || ch == '/' || ch == '\\'
            || ch == 0x061c || ch == 0x200e || ch == 0x200f
            || (ch >= 0x2028 && ch <= 0x202e) || (ch >= 0x2066 && ch <= 0x2069))
            ch = '_';
    }
    auto value = CefString(name).ToString();
    return value.size() <= 255 ? value : std::string {};
}

std::string origin(const CefString& url)
{
    CefURLParts parts;
    if (url.length() > 8192 || !CefParseURL(url, parts))
        return {};
    if (CefString(&parts.scheme) != "https" && CefString(&parts.scheme) != "http")
        return {};
    auto value = CefString(&parts.origin).ToString();
    if (value.ends_with('/'))
        value.pop_back();
    return value;
}

}

// CEF writes only inside a private folder beside the chosen file. The panel
// sends a path without the identity of a file approved for replacement, so
// publication must leave any existing file or link alone.
struct Downloads::Target final : public CefBaseRefCounted {
    explicit Target(std::string path)
        : path(std::move(path))
    {
    }

    bool prepare()
    {
        auto file = std::filesystem::path(path);
        name = file.filename();
        if (!file.is_absolute() || name.empty() || file.lexically_normal() != file || path.find('\0') != std::string::npos)
            return false;
        auto parent = file.parent_path();
        directory = open(parent.c_str(), O_PATH | O_DIRECTORY | O_CLOEXEC);
        struct stat existing;
        if (directory < 0 || !fstatat(directory, name.c_str(), &existing, AT_SYMLINK_NOFOLLOW) || errno != ENOENT)
            return false;
        uint64_t nonce;
        if (getrandom(&nonce, sizeof(nonce), 0) != sizeof(nonce))
            return false;
        auto folder = ".olo-browser-" + std::to_string(nonce);
        if (mkdirat(directory, folder.c_str(), 0700))
            return false;
        scratch = std::move(folder);
        staging = openat(directory, scratch.c_str(), O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        struct stat permissions;
        if (staging < 0 || fstat(staging, &permissions) || permissions.st_uid != geteuid() || (permissions.st_mode & 0077))
            return false;
        temporary = parent / scratch / name;
        return true;
    }

    bool publish()
    {
        int fd = openat(staging, name.c_str(), O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
        if (fd < 0)
            return false;
        struct stat saved, current;
        bool safe = !fstat(fd, &saved) && S_ISREG(saved.st_mode) && saved.st_nlink == 1
            && saved.st_uid == geteuid() && !lstat(temporary.c_str(), &current)
            && current.st_dev == saved.st_dev && current.st_ino == saved.st_ino && !fchmod(fd, 0600);
        close(fd);
        return safe && !cancelled && !renameat2(staging, name.c_str(), directory, name.c_str(), RENAME_NOREPLACE);
    }

    ~Target() override
    {
        if (!temporary.empty()) {
            unlinkat(staging, name.c_str(), 0);
            unlinkat(staging, (name + ".crdownload").c_str(), 0);
        }
        if (staging >= 0)
            close(staging);
        if (!scratch.empty())
            unlinkat(directory, scratch.c_str(), AT_REMOVEDIR);
        if (directory >= 0)
            close(directory);
    }

    std::string path;
    std::string name;
    std::string scratch;
    std::string temporary;
    int directory = -1;
    int staging = -1;
    std::atomic<bool> cancelled { false };

    IMPLEMENT_REFCOUNTING_EX(Target, CefDeleteOnFileUserVisibleThread);
};

struct Downloads::Transfer {
    uint64_t token;
    Json event;
    CefRefPtr<CefBeforeDownloadCallback> choice;
    CefRefPtr<CefDownloadItemCallback> control;
    CefRefPtr<Target> target;
    bool publishing = false;
};

Downloads::Downloads() = default;
Downloads::~Downloads() = default;

bool Downloads::transferring() const
{
    return !transfers.empty() || !earlyControls.empty();
}

bool Downloads::CanDownload(CefRefPtr<CefBrowser>, const CefString&, const CefString&)
{
    auto* page = static_cast<Page*>(this);
    return page->visible && !page->closing && transfers.size() < maxTransfers;
}

bool Downloads::OnBeforeDownload(CefRefPtr<CefBrowser> browser, CefRefPtr<CefDownloadItem> item,
    const CefString& suggested, CefRefPtr<CefBeforeDownloadCallback> callback)
{
    // Returning true claims the choice. Releasing the unused callback cancels
    // it in both CEF styles, without opening Chrome's own Save dialog.
    if (!CanDownload(browser, {}, {}) || !item->IsValid() || !item->IsInProgress() || transfers.contains(item->GetId()))
        return true;
    auto token = ++nextTransfer;
    Json event { { "type", "download" }, { "download", token }, { "restored", false },
        { "url", origin(item->GetURL()) }, { "received", 0 }, { "status", Receiving }, { "resumable", false } };
    if (auto total = item->GetTotalBytes(); total > 0)
        event["total"] = total;
    auto key = item->GetId();
    auto first = earlyControls.extract(key);
    transfers.emplace(key, Transfer { token, std::move(event), callback, first.empty() ? nullptr : first.mapped() });
    static_cast<Page*>(this)->owner.post({ { "type", "app_ask_user_for_download_path" },
        { "request_id", token }, { "file", suggestion(suggested) } });
    return true;
}

bool Downloads::download(const std::string& type, const Json& command)
{
    bool choosing = type == "download_path";
    if (!choosing && type != "cancel" && type != "pause" && type != "resume")
        return false;
    auto token = command.at(choosing ? "request" : "download").get<uint64_t>();
    auto found = std::find_if(transfers.begin(), transfers.end(), [token](auto& pair) { return pair.second.token == token; });
    if (found == transfers.end())
        return false;
    auto key = found->first;
    auto& transfer = found->second;
    if (choosing) {
        if (transfer.target)
            return true;
        auto& path = command.at("path");
        if (!path.is_string() || path.get_ref<const std::string&>().empty() || static_cast<Page*>(this)->closing) {
            finish(key, Cancelled);
            return true;
        }
        transfer.target = new Target(path.get<std::string>());
        transfer.event["path"] = path;
        static_cast<Page*>(this)->owner.post(transfer.event);
        if (!CefPostTask(TID_FILE_USER_BLOCKING, base::BindOnce(&Downloads::onDisk, this, key, transfer.target, false)))
            finish(key, Failed);
    } else if (transfer.publishing) {
        // CEF has finished. Report the outcome of the atomic rename.
        return true;
    } else if (type == "cancel") {
        if (transfer.choice || transfer.control)
            finish(key, Cancelled);
        else
            transfer.target->cancelled = true;
    } else if (auto action = transfer.control) {
        if (type == "pause")
            action->Pause();
        else
            action->Resume();
    }
    return true;
}

// File tasks hold the page alive, but only the UI thread touches its transfer
// list. A tab can close or cancel while either task runs.
void Downloads::onDisk(uint32_t key, CefRefPtr<Target> target, bool publish)
{
    bool ok = publish ? target->publish() : target->prepare();
    CefPostTask(TID_UI, base::BindOnce(&Downloads::onResult, this, key, target, publish, ok));
}

void Downloads::onResult(uint32_t key, CefRefPtr<Target> target, bool publish, bool ok)
{
    auto found = transfers.find(key);
    if (found == transfers.end() || found->second.target != target)
        return;
    if (!ok || publish) {
        finish(key, ok ? Complete : Failed);
        return;
    }
    auto choice = std::move(found->second.choice);
    choice->Continue(target->temporary, false);
}

void Downloads::OnDownloadUpdated(CefRefPtr<CefBrowser>, CefRefPtr<CefDownloadItem> item, CefRefPtr<CefDownloadItemCallback> control)
{
    // CEF can send updates before it asks for a path or after cancellation.
    if (!item->IsValid())
        return;
    auto key = item->GetId();
    auto found = transfers.find(key);
    if (found == transfers.end()) {
        // Keep the first Cancel handle even if the server sends no more bytes.
        if (!item->IsInProgress() || static_cast<Page*>(this)->closing)
            earlyControls.erase(key);
        else if (earlyControls.size() < maxTransfers)
            earlyControls[key] = control;
        return;
    }
    if (found->second.publishing)
        return;
    auto& transfer = found->second;
    if (item->IsCanceled() || item->IsInterrupted()) {
        transfer.control = nullptr;
        finish(key, item->IsCanceled() ? Cancelled : Failed);
        return;
    }
    transfer.control = control;
    if (transfer.choice)
        return;
    if (transfer.target->cancelled) {
        finish(key, Cancelled);
        return;
    }
    auto& event = transfer.event;
    event["received"] = std::max<int64_t>(0, item->GetReceivedBytes());
    if (item->IsComplete()) {
        transfer.publishing = true;
        if (item->GetFullPath().ToString() != transfer.target->temporary
            || !CefPostTask(TID_FILE_USER_VISIBLE, base::BindOnce(&Downloads::onDisk, this, key, transfer.target, true)))
            finish(key, Failed);
        return;
    }
    event["status"] = item->IsPaused() ? Paused : Receiving;
    event["rate"] = std::max<int64_t>(0, item->GetCurrentSpeed());
    if (auto total = item->GetTotalBytes(); total > 0)
        event["total"] = total;
    event["resumable"] = !!control;
    static_cast<Page*>(this)->owner.post(event);
}

void Downloads::finish(uint32_t key, int status)
{
    // CEF can report a cancellation during Cancel() itself.
    auto node = transfers.extract(key);
    auto& transfer = node.mapped();
    if (transfer.target) {
        transfer.target->cancelled = status != Complete;
        transfer.event["status"] = status;
        transfer.event["resumable"] = false;
        static_cast<Page*>(this)->owner.post(std::move(transfer.event));
    }
    if (status == Cancelled && !transfer.choice && transfer.control && !transfer.publishing)
        transfer.control->Cancel();
}

void Downloads::stopDownloads()
{
    earlyControls.clear();
    while (!transfers.empty())
        finish(transfers.begin()->first, Cancelled);
}
