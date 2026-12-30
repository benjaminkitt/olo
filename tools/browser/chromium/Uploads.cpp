#include "Browser.h"
#include "include/wrapper/cef_closure_task.h"
#include "include/wrapper/cef_helpers.h"
#include <algorithm>
#include <atomic>
#include <cerrno>
#include <cstdlib>
#include <fcntl.h>
#include <filesystem>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <unistd.h>

namespace {

uint64_t nextPicker = 0;

bool basenameOnly(const std::string& name)
{
    return !name.empty() && name.size() <= 255 && name != "." && name != ".."
        && std::none_of(name.begin(), name.end(), [](unsigned char c) { return c < 32 || c == 127 || c == '/' || c == '\\'; });
}

}

// Chromium needs names that remain readable after Continue returns. Only
// name the snapshots Browser sent, inside this worker's private directory.
// A separate subdirectory per file permits duplicate basenames.
struct Uploads::Batch final : public CefBaseRefCounted {
    std::vector<int> handles;
    std::vector<std::string> names;
    std::string directory;
    std::vector<CefString> paths;
    std::atomic<bool> cancelled = false;

    bool copy(int source, int output, const struct stat& info)
    {
        off_t offset = 0;
        while (offset < info.st_size) {
            if (cancelled)
                return false;
            auto count = sendfile(output, source, &offset, std::min<off_t>(1024 * 1024, info.st_size - offset));
            if (count < 0 && errno == EINTR)
                continue;
            if (count <= 0)
                return false;
        }
        timespec times[] { info.st_atim, info.st_mtim };
        return !futimens(output, times);
    }

    bool stage(int fd, const std::string& path)
    {
        struct stat info {};
        int flags = fcntl(fd, F_GETFL);
        if (flags < 0 || (flags & (O_ACCMODE | O_PATH)) != O_RDONLY || fstat(fd, &info)
            || !S_ISREG(info.st_mode) || info.st_nlink || info.st_uid != geteuid())
            return false;

        // scratch_file uses O_TMPFILE. On the same filesystem a link
        // preserves the selected bytes and modification time without a copy.
        auto held = "/proc/self/fd/" + std::to_string(fd);
        if (!linkat(AT_FDCWD, held.c_str(), AT_FDCWD, path.c_str(), AT_SYMLINK_FOLLOW))
            return !fchmod(fd, 0400);

        // Private profiles often live on a different filesystem.
        int output = open(path.c_str(), O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC | O_NOFOLLOW, 0400);
        if (output < 0)
            return false;
        bool complete = copy(fd, output, info);
        return !close(output) && complete;
    }

    bool prepare()
    {
        std::error_code error;
        auto cwd = std::filesystem::current_path(error);
        if (error || cancelled)
            return false;
        auto folder = (cwd / "upload-XXXXXX").string();
        if (!mkdtemp(folder.data()))
            return false;
        directory = std::move(folder);
        for (size_t i = 0; i < handles.size(); ++i) {
            auto subdir = directory + "/" + std::to_string(i);
            if (cancelled || mkdir(subdir.c_str(), 0700))
                return false;
            auto path = subdir + "/" + names[i];
            if (!stage(handles[i], path))
                return false;
            paths.emplace_back(path);
        }
        for (auto fd : handles)
            close(fd);
        handles.clear();
        return true;
    }

    ~Batch() override
    {
        for (auto fd : handles)
            close(fd);
        if (directory.empty())
            return;
        for (size_t i = 0; i < names.size(); ++i) {
            auto subdir = directory + "/" + std::to_string(i);
            unlink((subdir + "/" + names[i]).c_str());
            rmdir(subdir.c_str());
        }
        rmdir(directory.c_str());
    }

    IMPLEMENT_REFCOUNTING_EX(Batch, CefDeleteOnFileUserVisibleThread);
};

Uploads::Uploads() = default;
Uploads::~Uploads() = default;

bool Uploads::OnFileDialog(CefRefPtr<CefBrowser> browser, FileDialogMode mode, const CefString&, const CefString&,
    const std::vector<CefString>& filters, const std::vector<CefString>&, const std::vector<CefString>&, CefRefPtr<CefFileDialogCallback> callback)
{
    // CEF doesn't identify the initiating frame. Don't label another
    // frame's request with the address of the top-level page.
    auto* page = static_cast<Page*>(this);
    auto frame = browser->GetMainFrame();
    if (picker_ || (mode != FILE_DIALOG_OPEN && mode != FILE_DIALOG_OPEN_MULTIPLE)
        || !page->browser || page->closing || !page->visible || !page->serial() || page->checking_close()
        || browser->GetFrameCount() != 1 || !frame || !frame->IsValid() || browser->IsLoading()) {
        callback->Cancel();
        return true;
    }
    auto origin = page->uploadOrigin();
    if (origin.empty()) {
        callback->Cancel();
        return true;
    }
    picker_ = callback;
    request_ = ++nextPicker;
    multiple_ = mode == FILE_DIALOG_OPEN_MULTIPLE;
    document_ = page->serial();
    frame_ = frame->GetIdentifier();
    url_ = frame->GetURL();
    Json accepts = Json::array();
    for (const auto& value : filters) {
        if (accepts.size() == 64)
            break;
        if (!value.empty() && value.length() <= 128)
            accepts.push_back(value.ToString());
    }
    page->send("file_picker", { { "request", request_ }, { "origin", origin }, { "multiple", multiple_ }, { "accepts", std::move(accepts) } });
    return true;
}

bool Uploads::currentPicker()
{
    auto* page = static_cast<Page*>(this);
    if (!picker_ || !page->browser || !page->visible || page->closing || page->checking_close()
        || page->serial() != document_ || page->browser->IsLoading() || page->browser->GetFrameCount() != 1)
        return false;
    auto frame = page->browser->GetMainFrame();
    return frame && frame->IsValid() && frame->GetIdentifier() == frame_ && frame->GetURL() == url_;
}

void Uploads::selectedFiles(const Json& command, std::span<const int> files)
{
    if (!picker_ || command.contains("drop_at") || command.at("request") != request_)
        return;
    auto names = command.find("names");
    if (files.empty() || files.size() > limit || (!multiple_ && files.size() != 1)
        || names == command.end() || !names->is_array() || names->size() != files.size() || !currentPicker())
        return cancelPicker();
    if (preparing_)
        return;
    CefRefPtr<Batch> batch = new Batch;
    for (size_t i = 0; i < files.size(); ++i) {
        auto* name = names->at(i).get_ptr<const std::string*>();
        if (!name || !basenameOnly(*name))
            return cancelPicker();
        int held = fcntl(files[i], F_DUPFD_CLOEXEC, 3);
        if (held < 0)
            return cancelPicker();
        batch->handles.push_back(held);
        batch->names.push_back(*name);
    }
    preparing_ = batch;
    if (!CefPostTask(TID_FILE_USER_VISIBLE, base::BindOnce(&Uploads::prepare, this, batch)))
        cancelPicker();
}

void Uploads::prepare(CefRefPtr<Batch> batch)
{
    bool ok = batch->prepare();
    CefPostTask(TID_UI, base::BindOnce(&Uploads::prepared, this, batch, ok));
}

void Uploads::prepared(CefRefPtr<Batch> batch, bool ok)
{
    if (preparing_ != batch)
        return;
    if (!ok || !currentPicker())
        return cancelPicker();
    shared_.push_back(std::move(preparing_));
    auto callback = std::move(picker_);
    callback->Continue(batch->paths);
}

void Uploads::cancelPicker()
{
    if (preparing_) {
        preparing_->cancelled = true;
        preparing_ = nullptr;
    }
    if (auto callback = std::move(picker_))
        callback->Cancel();
}

void Uploads::clearUploads()
{
    cancelPicker();
    shared_.clear();
}
