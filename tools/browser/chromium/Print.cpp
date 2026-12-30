#include "Browser.h"
#include "include/cef_print_handler.h"
#include "include/wrapper/cef_closure_task.h"
#include <cerrno>
#include <cmath>
#include <fcntl.h>
#include <memory>
#include <poll.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

namespace {

bool previewSocket(int fd)
{
    int type;
    socklen_t size = sizeof(type);
    if (fd < 0 || getsockopt(fd, SOL_SOCKET, SO_TYPE, &type, &size) || type != SOCK_STREAM)
        return false;
    sockaddr_storage peer {};
    size = sizeof(peer);
    return getpeername(fd, reinterpret_cast<sockaddr*>(&peer), &size) == 0 && peer.ss_family == AF_UNIX;
}

// PrintToPDF needs a path. A memfd gives Chromium one without leaving a
// copy of the document behind, including in a private window.
struct Output {
    explicit Output(int fd)
        : socket(fcntl(fd, F_DUPFD_CLOEXEC, 3))
        , pdf(memfd_create("olo-browser-pdf", MFD_CLOEXEC))
    {
    }
    ~Output()
    {
        if (pdf >= 0)
            close(pdf);
        if (socket >= 0)
            close(socket);
    }

    // Print Preview reads until EOF. Closing the socket also lets it report
    // an incomplete document when a write fails.
    static void stream(std::unique_ptr<Output> file)
    {
        struct stat info {};
        if (fstat(file->pdf, &info) || info.st_size > 128 * 1024 * 1024)
            return;
        char bytes[64 * 1024];
        for (off_t at = 0; at < info.st_size;) {
            ssize_t count = pread(file->pdf, bytes, sizeof(bytes), at);
            if (count < 0 && errno == EINTR)
                continue;
            if (count <= 0)
                return;
            for (ssize_t sent = 0; sent < count;) {
                auto n = send(file->socket, bytes + sent, count - sent, MSG_NOSIGNAL | MSG_DONTWAIT);
                if (n < 0 && errno == EINTR)
                    continue;
                if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                    pollfd output { file->socket, POLLOUT, 0 };
                    if (poll(&output, 1, 3000) > 0 && (output.revents & POLLOUT))
                        continue;
                }
                if (n <= 0)
                    return;
                sent += n;
            }
            at += count;
        }
    }

    const int socket;
    const int pdf;
};

class Printer final : public CefPrintHandler, public CefPdfPrintCallback {
public:
    void preview(CefRefPtr<CefBrowser> browser, int fd, int width, int height)
    {
        if (job || width < 144000 || width > 1440000 || height < 144000 || height > 1440000 || !previewSocket(fd))
            return;
        auto output = std::make_unique<Output>(fd);
        if (output->socket < 0 || output->pdf < 0)
            return;

        // Browser sends thousandths of a point. CEF takes inches.
        CefPdfPrintSettings settings;
        settings.paper_width = paperWidth = width / 72000.;
        settings.paper_height = paperHeight = height / 72000.;
        settings.margin_type = PDF_PRINT_MARGIN_CUSTOM;
        settings.margin_top = settings.margin_right = settings.margin_bottom = settings.margin_left = 0.5;
        settings.print_background = true;
        settings.generate_tagged_pdf = true;
        // Include the first excess page so Preview rejects an oversized
        // document instead of printing a partial copy.
        CefString(&settings.page_ranges) = "1-501";
        job = std::move(output);
        browser->GetHost()->PrintToPDF("/proc/self/fd/" + std::to_string(job->pdf), settings, this);
    }

    void OnPdfPrintFinished(const CefString&, bool ok) override
    {
        auto output = std::move(job);
        if (ok && output)
            CefPostTask(TID_FILE_USER_BLOCKING, base::BindOnce(&Output::stream, std::move(output)));
    }

    CefSize GetPdfPaperSize(CefRefPtr<CefBrowser>, int dpi) override
    {
        return CefSize(std::lround(paperWidth * dpi), std::lround(paperHeight * dpi));
    }

    void OnPrintStart(CefRefPtr<CefBrowser> browser) override
    {
        // A site's window.print() asks Olo to show its own preview.
        if (!job && browser->IsValid()) {
            if (auto client = browser->GetHost()->GetClient())
                static_cast<Page*>(client.get())->send("view_request_print");
        }
    }

    void OnPrintSettings(CefRefPtr<CefBrowser> browser, CefRefPtr<CefPrintSettings> settings, bool defaults) override
    {
        if (defaults) {
            settings->SetDPI(300);
            auto paper = GetPdfPaperSize(browser, 300);
            settings->SetPrinterPrintableArea(paper, CefRect(0, 0, paper.width, paper.height), false);
        }
    }

    bool OnPrintDialog(CefRefPtr<CefBrowser>, bool, CefRefPtr<CefPrintDialogCallback>) override { return false; }
    bool OnPrintJob(CefRefPtr<CefBrowser>, const CefString&, const CefString&, CefRefPtr<CefPrintJobCallback>) override { return false; }
    void OnPrintReset(CefRefPtr<CefBrowser>) override { }

private:
    double paperWidth = 8.5;
    double paperHeight = 11;
    std::unique_ptr<Output> job;
    IMPLEMENT_REFCOUNTING(Printer);
};

}

CefRefPtr<CefPrintHandler> Page::GetPrintHandler()
{
    if (!printer)
        printer = new Printer;
    return printer;
}

void Page::print(const Json& cmd, int printFd)
{
    if (!browser || closing || !serial())
        return;
    auto frame = browser->GetMainFrame();
    if (!frame || !frame->IsValid() || frame->GetURL() != cmd.at("url").get_ref<const std::string&>())
        return;
    static_cast<Printer*>(GetPrintHandler().get())->preview(browser, printFd, cmd.at("width"), cmd.at("height"));
}
