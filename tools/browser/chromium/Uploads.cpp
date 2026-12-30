#include "Browser.h"
#include "include/cef_devtools_message_observer.h"
#include "include/cef_parser.h"
#include "include/wrapper/cef_closure_task.h"
#include "include/wrapper/cef_helpers.h"
#include <algorithm>
#include <atomic>
#include <cerrno>
#include <climits>
#include <cstdlib>
#include <fcntl.h>
#include <filesystem>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <unistd.h>

namespace {

uint64_t nextPicker = 0;

bool validComponent(std::string_view name, bool folder)
{
    if (name.empty() || name.size() > 255 || name == "." || name == ".." || (folder && name.front() == '.'))
        return false;
    // Blink normalizes backslashes in webkitRelativePath. An ordinary
    // Linux filename keeps them. Match Browser's folder_name checks.
    for (auto c : CefString(std::string(name)).ToString16()) {
        if (c == '/' || c < 32 || (c >= 127 && c <= 159))
            return false;
        if (folder && (c == '\\' || c == 0x061c || c == 0x200e || c == 0x200f
                || (c >= 0x2028 && c <= 0x202e) || (c >= 0x2066 && c <= 0x2069)))
            return false;
    }
    return true;
}

}

// Chromium needs names that remain readable after selection. Only
// name the snapshots Browser sent, inside this worker's private directory.
// A separate subdirectory per file permits duplicate basenames.
struct Uploads::Batch final : public CefBaseRefCounted {
    std::vector<int> handles;
    std::vector<std::string> names;
    std::string directory;
    std::vector<std::string> paths;
    std::string root;
    std::atomic<bool> cancelled = false;
    int stageError = 0;

    bool addName(std::string_view name, bool folder)
    {
        if (!folder && !validComponent(name, false))
            return false;
        if (folder) {
            auto slash = name.find('/');
            if (slash == name.npos || slash == 0 || name.size() >= 4096)
                return false;
            if (root.empty())
                root = name.substr(0, slash);
            if (name.substr(0, slash) != root)
                return false;
            auto rest = name;
            for (;;) {
                auto next = rest.find('/');
                if (!validComponent(rest.substr(0, next), true))
                    return false;
                if (next == rest.npos)
                    break;
                rest.remove_prefix(next + 1);
            }
        }
        names.emplace_back(name);
        return true;
    }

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
        if (!complete)
            stageError = errno;
        return !close(output) && complete;
    }

    bool prepare()
    {
        std::error_code error;
        auto cwd = std::filesystem::current_path(error);
        if (error || cancelled)
            return false;
        auto folder = (cwd / "upload-XXXXXX").string();
        if (!mkdtemp(folder.data())) {
            stageError = errno;
            return false;
        }
        directory = std::move(folder);
        if (!root.empty())
            paths.push_back(directory + "/" + root);
        for (size_t i = 0; i < handles.size(); ++i) {
            auto path = std::filesystem::path(directory);
            if (root.empty())
                path /= std::to_string(i);
            path /= names[i];
            if (path.native().size() >= PATH_MAX) {
                stageError = ENAMETOOLONG;
                return false;
            }
            std::filesystem::create_directories(path.parent_path(), error);
            if (error || cancelled || !stage(handles[i], path.string())) {
                if (!stageError)
                    stageError = error ? error.value() : errno;
                return false;
            }
            paths.emplace_back(path.string());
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
        std::error_code error;
        std::filesystem::remove_all(directory, error);
    }

    IMPLEMENT_REFCOUNTING_EX(Batch, CefDeleteOnFileUserVisibleThread);
};

// Browser's drop panel names the top-level site. CEF's native drag API
// hit-tests each step afresh and can retarget the drop to a child frame.
// Keep the drop in this document and withhold files until both handlers
// have finished and the same element is still under the pointer.
static constexpr char beginDrop[] = R"JS(function(drop) {
    if (top !== self || window.origin !== drop.origin) return null
    const doc = document, x = drop.x / devicePixelRatio, y = drop.y / devicePixelRatio
    const node = doc.elementFromPoint(x, y)
    if (!node || node.matches('iframe,frame,object,embed')) return null
    const field = node instanceof HTMLInputElement && node.type === 'file'
    if (field && (node.webkitdirectory || node.matches(':disabled'))) return null
    const valid = () => document === doc && window.origin === drop.origin &&
        node.ownerDocument === doc && node.isConnected && doc.elementFromPoint(x, y) === node &&
        (!field || (node.type === 'file' && !node.webkitdirectory && !node.matches(':disabled')))
    const target = doc.createElement('input')
    target.type = 'file'
    target.multiple = true
    target.deliver = count => {
        if (!valid() || target.files.length !== count) return false
        const drag = (type, dataTransfer) => !node.dispatchEvent(new DragEvent(type, {
            clientX:x, clientY:y, bubbles:true, composed:true, cancelable:true, dataTransfer
        }))
        const motion = new DataTransfer()
        drag('dragenter', motion)
        if (!valid()) return false
        const taking = drag('dragover', motion)
        if (!valid() || (!field && !taking)) return false
        const data = new DataTransfer()
        for (const file of target.files) data.items.add(file)
        const handled = drag('drop', data)
        data.items.clear()
        if (!handled && field && valid()) {
            if (count > 1 && !node.multiple) {
                const first = new DataTransfer()
                first.items.add(target.files[0])
                node.files = first.files
            } else {
                node.files = target.files
            }
            node.dispatchEvent(new Event('input', {bubbles:true, composed:true}))
            node.dispatchEvent(new Event('change', {bubbles:true}))
        }
        return true
    }
    return target
})JS";

static bool recipient(const std::string& origin)
{
    if (origin == "file://")
        return true;
    CefURLParts parts;
    if (origin.empty() || origin.size() > 270 || !CefParseURL(origin, parts)
        || !(CefString(&parts.scheme) == "https" || CefString(&parts.scheme) == "http"))
        return false;
    auto site = CefString(&parts.origin).ToString();
    return !site.empty() && (origin == site || origin + "/" == site);
}

// Assign the drop command before sending it. Chromium can reply before
// SendDevToolsMessage returns. CEF uses positive IDs for main-page methods
// and Theme uses small negative IDs for child sessions.
static int nextCommand = INT_MIN;

struct Uploads::Request {
    uint64_t id = ++nextPicker;
    uint64_t serial;
    CefRefPtr<CefFrame> frame;
    CefRefPtr<CefFileDialogCallback> callback;
    bool multiple = false;
    bool directory = false;

    // Only drops need a hit test in the renderer.
    Json drop;
    std::string group;
    std::string target;
    int command = 0;
    enum Step { MainFrame, World, Input, Populate, Deliver } step = MainFrame;

    bool send(Page& page, const char* method, Json params)
    {
        if (!page.browser)
            return false;
        if (nextCommand == -1)
            nextCommand = INT_MIN;
        command = nextCommand++;
        Json packet { { "id", command }, { "method", method }, { "params", std::move(params) } };
        auto text = packet.dump();
        return page.browser->GetHost()->SendDevToolsMessage(text.data(), text.size());
    }

    void issue(Page& page, Step next, const char* method, Json params)
    {
        step = next;
        if (!send(page, method, std::move(params)))
            page.cancelPicker();
    }

    void result(Page& page, const Json& result)
    {
        command = 0;
        if (result.contains("exceptionDetails"))
            return page.cancelPicker();
        if (step == MainFrame) {
            return issue(page, World, "Page.createIsolatedWorld", {
                { "frameId", result.at("frameTree").at("frame").at("id") }, { "worldName", "Olo file drop" } });
        }
        if (step == World) {
            return issue(page, Input, "Runtime.callFunctionOn", { { "executionContextId", result.at("executionContextId") },
                { "functionDeclaration", beginDrop }, { "objectGroup", group }, { "silent", true },
                { "arguments", Json::array({ Json { { "value", drop } } }) } });
        }
        if (step == Input) {
            target = result.at("result").at("objectId").get<std::string>();
            return issue(page, Populate, "DOM.setFileInputFiles", { { "objectId", target }, { "files", page.preparing_->paths } });
        }
        if (step == Populate) {
            return issue(page, Deliver, "Runtime.callFunctionOn", { { "objectId", target },
                { "functionDeclaration", "function(count){return this.deliver(count)}" },
                { "arguments", Json::array({ Json { { "value", page.preparing_->names.size() } } }) },
                { "returnByValue", true }, { "silent", true } });
        }
        page.finishPicker(result.at("result").at("value") == true);
    }
};

class Uploads::Monitor final : public CefDevToolsMessageObserver {
public:
    explicit Monitor(Page& page) : page_(page) { }

    void OnDevToolsMethodResult(CefRefPtr<CefBrowser>, int id, bool success, const void* bytes, size_t size) override
    {
        auto& pending = page_.picker_;
        if (!pending || !pending->command || pending->command != id)
            return;
        if (!success || !page_.currentPicker() || !bytes || !size || size > (1 << 20))
            return page_.cancelPicker();
        try {
            pending->result(page_, Json::parse(std::string_view(static_cast<const char*>(bytes), size)));
        } catch (const Json::exception&) {
            page_.cancelPicker();
        }
    }

    void OnDevToolsAgentDetached(CefRefPtr<CefBrowser>) override
    {
        if (page_.picker_ && !page_.picker_->callback)
            page_.finishPicker(false, true);
    }

private:
    Page& page_;
    IMPLEMENT_REFCOUNTING(Monitor);
};

Uploads::Uploads() = default;
Uploads::~Uploads() = default;

void Uploads::endUploads()
{
    observing_ = nullptr;
    clearUploads();
}

bool Uploads::OnFileDialog(CefRefPtr<CefBrowser> browser, FileDialogMode mode, const CefString& title, const CefString& frameId,
    const std::vector<CefString>& filters, const std::vector<CefString>&, const std::vector<CefString>&, CefRefPtr<CefFileDialogCallback> callback)
{
    // Only the native upload panel in 0004-picker.patch can supply this
    // marker. Its origin and frame ID both come from the RenderFrameHost.
    static constexpr std::string_view marker = "olo-file-picker-v1:";
    auto* page = static_cast<Page*>(this);
    auto info = title.ToString();
    if (picker_ || !available() || !browser->IsSame(page->browser) || !info.starts_with(marker)
        || (mode != FILE_DIALOG_OPEN && mode != FILE_DIALOG_OPEN_MULTIPLE && mode != FILE_DIALOG_OPEN_FOLDER)) {
        callback->Cancel();
        return true;
    }
    auto origin = info.substr(marker.size());
    auto frame = browser->GetFrameByIdentifier(frameId);
    if (!frame || !frame->IsValid() || !recipient(origin) || (origin == "file://" && !frame->IsMain())) {
        callback->Cancel();
        return true;
    }
    picker_ = std::make_unique<Request>();
    picker_->serial = page->serial();
    picker_->frame = frame;
    picker_->callback = callback;
    picker_->multiple = mode == FILE_DIALOG_OPEN_MULTIPLE;
    picker_->directory = mode == FILE_DIALOG_OPEN_FOLDER;
    Json accepts = Json::array();
    for (const auto& filter : filters) {
        if (accepts.size() == 64)
            break;
        if (filter.length() && filter.length() <= 128)
            accepts.push_back(filter.ToString());
    }
    page->send("file_picker", { { "request", picker_->id }, { "origin", origin }, { "multiple", picker_->multiple },
        { "directory", picker_->directory }, { "accepts", std::move(accepts) } });
    return true;
}

void Uploads::pickerNavigation(CefRefPtr<CefFrame> frame)
{
    if (picker_ && (frame->IsMain() || frame->GetIdentifier() == picker_->frame->GetIdentifier()))
        cancelPicker();
}

void Uploads::OnFrameDetached(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame> frame)
{
    if (picker_ && frame->GetIdentifier() == picker_->frame->GetIdentifier())
        finishPicker(false, true);
}

bool Uploads::available()
{
    auto* page = static_cast<Page*>(this);
    return page->browser && page->visible && !page->closing && !page->checking_close() && page->serial();
}

bool Uploads::currentPicker()
{
    auto* page = static_cast<Page*>(this);
    return picker_ && available() && page->serial() == picker_->serial && picker_->frame->IsValid()
        && (picker_->callback || page->dropOrigin() == picker_->drop.at("origin").get_ref<const std::string&>());
}

void Uploads::expireDrop(uint64_t id)
{
    if (picker_ && picker_->id == id && picker_->command)
        cancelPicker();
}

void Uploads::selectedFiles(const Json& command, std::span<const int> files)
{
    if (auto where = command.find("drop_at"); where != command.end()) {
        auto& page = *static_cast<Page*>(this);
        if (picker_ || !available() || where->at("space") != page.view || where->at("serial") != page.serial())
            return;
        int x = where->at("x"), y = where->at("y");
        auto origin = page.dropOrigin();
        if (origin.empty() || x < 0 || x >= page.pixelWidth() || y < 0 || y >= page.pixelHeight())
            return;
        auto frame = page.browser->GetMainFrame();
        if (!frame || !frame->IsValid())
            return;
        picker_ = std::make_unique<Request>();
        picker_->serial = page.serial();
        picker_->frame = frame;
        picker_->group = "olo-drop-" + std::to_string(picker_->id);
        picker_->multiple = true;
        picker_->drop = { { "x", x }, { "y", y }, { "origin", origin } };
    } else if (!picker_ || !picker_->callback || preparing_ || command.at("request") != picker_->id) {
        return;
    }
    auto names = command.find("names");
    if (files.empty() || files.size() > limit || (!picker_->directory && !picker_->multiple && files.size() != 1)
        || names == command.end() || !names->is_array() || names->size() != files.size() || !currentPicker())
        return cancelPicker();
    CefRefPtr<Batch> batch = new Batch;
    for (size_t i = 0; i < files.size(); ++i) {
        auto* name = names->at(i).get_ptr<const std::string*>();
        if (!name || !batch->addName(*name, picker_->directory))
            return cancelPicker();
        int held = fcntl(files[i], F_DUPFD_CLOEXEC, 3);
        if (held < 0)
            return cancelPicker();
        batch->handles.push_back(held);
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
    if (!currentPicker())
        return cancelPicker();
    if (!ok) {
        auto issue = batch->stageError == ENAMETOOLONG ? "name" : batch->stageError == ENOSPC || batch->stageError == EDQUOT ? "space" : "io";
        static_cast<Page*>(this)->send("file_upload_failed", { { "document", picker_->serial }, { "issue", issue } });
        return cancelPicker();
    }
    if (picker_->callback)
        return finishPicker(true);

    auto& page = *static_cast<Page*>(this);
    if (!observing_)
        observing_ = page.browser->GetHost()->AddDevToolsMessageObserver(new Monitor(page));
    if (!observing_ || !CefPostDelayedTask(TID_UI, base::BindOnce(&Uploads::expireDrop, this, picker_->id), 10000))
        return cancelPicker();
    picker_->issue(page, Request::MainFrame, "Page.getFrameTree", Json::object());
}

void Uploads::finishPicker(bool delivered, bool detached)
{
    auto pending = std::move(picker_);
    if (!pending)
        return;
    auto& page = *static_cast<Page*>(this);
    auto batch = std::move(preparing_);
    if (delivered)
        shared_.push_back(batch);
    else if (batch)
        batch->cancelled = true;

    if (auto callback = pending->callback) {
        if (delivered) {
            // The first path for a directory is its root. The remaining
            // paths are exactly the files listed in Olo's confirmation.
            std::vector<CefString> paths(batch->paths.begin(), batch->paths.end());
            callback->Continue(paths);
        } else {
            if (!batch)
                page.send("file_picker_closed", { { "request", pending->id } });
            if (detached)
                CefPostTask(TID_UI, base::BindOnce(&CefFileDialogCallback::Cancel, callback));
            else
                callback->Cancel();
        }
    } else if (!detached && page.browser && !page.closing && !pending->target.empty()) {
        pending->send(page, "Runtime.releaseObjectGroup", { { "objectGroup", pending->group } });
    }
}

void Uploads::cancelPicker()
{
    finishPicker(false);
}

void Uploads::clearUploads()
{
    cancelPicker();
    shared_.clear();
}
