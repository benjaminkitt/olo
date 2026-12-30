// The worker's main thread runs Chromium. Only the reader blocks on Browser
// commands. CEF sends its renderer, network and other work to olo-cef.
#include "Browser.h"
#include "Gpu.h"
#include "Engine.h"
#include "include/base/cef_callback.h"
#include "include/cef_app.h"
#include "include/cef_version.h"
#include "include/wrapper/cef_closure_task.h"
#include <cerrno>
#include <cstdlib>
#include <filesystem>
#include <fontconfig/fontconfig.h>
#include <new>
#include <optional>
#include <semaphore>
#include <string.h>
#include <sys/socket.h>
#include <thread>
#include <unistd.h>
#include <utility>

struct OloEngine {
    OloLaunch launch;
};

namespace {

// The UI task owns the descriptors through dispatch, including when CEF
// discards the task at shutdown.
struct Attachment {
    explicit Attachment(msghdr& packet)
    {
        for (auto* header = CMSG_FIRSTHDR(&packet); header; header = CMSG_NXTHDR(&packet, header)) {
            if (header->cmsg_level == SOL_SOCKET && header->cmsg_type == SCM_RIGHTS) {
                auto* start = reinterpret_cast<int*>(CMSG_DATA(header));
                files.insert(files.end(), start, start + (header->cmsg_len - CMSG_LEN(0)) / sizeof(int));
            }
        }
        if (packet.msg_flags & MSG_CTRUNC)
            clear();
    }
    Attachment(Attachment&&) = default;
    ~Attachment() { clear(); }
    void clear()
    {
        for (int fd : files)
            close(fd);
        files.clear();
    }
    std::vector<int> files;
};

bool ready(const OloLaunch& options, bool gpu)
{
    auto packet = Json { { "type", "ready" }, { "hub", getpid() }, { "gpu", gpu } }.dump();
    return options.event(options.context, packet.data(), packet.size(), nullptr, 0) == 0;
}

class Chromium final : public CefApp, public CefBrowserProcessHandler {
public:
    explicit Chromium(const OloLaunch& launch)
        : options(launch)
    {
    }

    CefRefPtr<CefBrowserProcessHandler> GetBrowserProcessHandler() override { return this; }

    void OnBeforeCommandLineProcessing(const CefString& process, CefRefPtr<CefCommandLine> line) override
    {
        if (!process.empty())
            return;
        Passkeys::configure(line, options);
        Gpu::configure(line);
        line->AppendSwitch("olo-file-picker");
        if (options.private_session) {
            // Chrome blocks File System Access under the private runtime
            // directory. Sites can still use file inputs and private storage.
            auto disabled = line->GetSwitchValue("disable-blink-features").ToString();
            if (!disabled.empty())
                disabled += ",";
            line->AppendSwitchWithValue("disable-blink-features", disabled + "FileSystemAccessLocal");
        } else {
            line->AppendSwitch("olo-read-only-picker");
        }
        line->AppendSwitch("disable-print-preview");
    }

    void OnBeforeChildProcessLaunch(CefRefPtr<CefCommandLine> line) override
    {
        if (!options.private_session && line->GetSwitchValue("type") == "renderer")
            line->AppendSwitch("olo-read-only-picker");
    }

    void OnRegisterCustomPreferences(cef_preferences_type_t type, CefRawPtr<CefPreferenceRegistrar> registrar) override
    {
        if (type != CEF_PREFERENCES_TYPE_REQUEST_CONTEXT)
            return;
        Policy::registerShield(registrar);
        auto enabled = CefValue::Create();
        CefString error;
        // Olo checks local dictionaries and owns the spelling menu.
        enabled->SetBool(false);
        registrar->SetDefaultPreference("browser.enable_spellchecking", enabled, error);
    }

    bool OnAlreadyRunningAppRelaunch(CefRefPtr<CefCommandLine>, const CefString&) override
    {
        // A second worker reports a busy profile. Suppress Chrome's default
        // action of opening a window in the first worker.
        return true;
    }

    void OnContextInitialized() override
    {
        // CEF may call this inside CefInitialize. Start on the first turn of
        // the message loop so even a failed ready event can quit it.
        if (!CefPostTask(TID_UI, base::BindOnce(&Chromium::start, this)))
            closing = true;
    }

    int run()
    {
        if (!closing)
            CefRunMessageLoop();
        closing = true;
        if (reader.joinable()) {
            reader.request_stop();
            // Wake either wait. The host owns the socket through close().
            ::shutdown(options.command_fd, SHUT_RD);
            slots.release();
            reader.join();
        }
        browser.reset();
        return status;
    }

private:
    void start()
    {
        if (closing)
            return;
        try {
            browser.emplace(options);
            // Verify the selected device, hardware GL and a shareable target
            // before accepting commands. CEF must then paint each page into a texture.
            if (Gpu::enabled())
                browser->firstFrames = GpuFrames::create({ options.modifiers, options.modifier_count });
            bool verified = bool(browser->firstFrames);
            if (!ready(options, verified) || (options.modifier_count && !verified)) {
                stop(2);
                return;
            }
            reader = std::jthread([this](std::stop_token token) { receive(token); });
        } catch (...) {
            stop(1);
        }
    }

    void stop(int result)
    {
        if (closing)
            return;
        closing = true;
        status = result;
        if (browser)
            browser->shutdown();
        else
            CefQuitMessageLoop();
    }

    void dispatch(Json command, Attachment output)
    {
        if (!closing) {
            try {
                browser->command(command, output.files);
            } catch (...) {
                stop(4);
            }
        }
        for (const auto* key : { "value", "payload", "pin" }) {
            auto it = command.find(key);
            if (it != command.end()) {
                if (auto* text = it->get_ptr<std::string*>())
                    explicit_bzero(text->data(), text->size());
            }
        }
        slots.release();
    }

    void receive(std::stop_token token)
    {
        char bytes[96 * 1024]; // browser-engine's wire::LIMIT
        int result = 4;
        while (true) {
            slots.acquire();
            if (token.stop_requested())
                return;
            iovec buffer { bytes, sizeof(bytes) };
            msghdr message {};
            message.msg_iov = &buffer;
            message.msg_iovlen = 1;
            alignas(cmsghdr) char control[CMSG_SPACE(Uploads::limit * sizeof(int))];
            message.msg_control = control;
            message.msg_controllen = sizeof(control);
            ssize_t size;
            do {
                size = recvmsg(options.command_fd, &message, MSG_CMSG_CLOEXEC);
            } while (size < 0 && errno == EINTR);
            if (size < 0)
                break;
            Attachment output(message);
            if (size == 0) {
                result = 0;
                break;
            }
            Json command;
            if (!(message.msg_flags & MSG_TRUNC))
                command = Json::parse(bytes, bytes + size, nullptr, false);
            explicit_bzero(bytes, size);
            if (!command.is_object())
                break;
            if (!output.files.empty() && command["type"] != "files" && command["type"] != "print")
                output.clear();
            if (!CefPostTask(TID_UI, base::BindOnce(&Chromium::dispatch, this, std::move(command), std::move(output))))
                return;
        }
        // Deliver EOF after the last command, including the final tab close.
        CefPostTask(TID_UI, base::BindOnce(&Chromium::stop, this, result));
    }

    const OloLaunch& options;
    std::optional<Browser> browser;
    std::jthread reader;
    // Eight outstanding commands and one wake-up for shutdown.
    std::counting_semaphore<9> slots { 8 };
    int status { 1 };
    bool closing { false };
    IMPLEMENT_REFCOUNTING(Chromium);
};

OloEngine* open_engine(const OloLaunch* launch)
{
    if (!launch || launch->size != sizeof(OloLaunch) || launch->command_fd < 0 || !launch->event
        || !launch->bin || launch->bin[0] != '/' || !launch->profile || launch->profile[0] != '/'
        || !launch->language || !launch->memory_limit_mib || (launch->modifier_count && !launch->modifiers))
        return nullptr;
    return new (std::nothrow) OloEngine { *launch };
}

// CEF reads its own Fontconfig settings. Give only this worker and its
// helpers the packaged fallback when the system has no emoji font.
void emojiFallback(const std::filesystem::path& root)
{
    std::error_code error;
    auto config = root / "lib/chromium/olo-fonts.conf";
    if (std::getenv("FONTCONFIG_FILE")
        || !std::filesystem::is_regular_file(root / "share/Lagom/fonts/NotoEmoji.ttf", error)
        || !std::filesystem::is_regular_file(config, error))
        return;
    auto* system = FcInitLoadConfigAndFonts();
    if (!system)
        return;
    auto* fonts = FcConfigGetFonts(system, FcSetSystem);
    bool found = false;
    for (int i = 0; fonts && i < fonts->nfont; ++i) {
        FcLangSet* languages = nullptr;
        if (FcPatternGetLangSet(fonts->fonts[i], FC_LANG, 0, &languages) == FcResultMatch
            && FcLangSetHasLang(languages, reinterpret_cast<const FcChar8*>("und-zsye")) == FcLangEqual) {
            found = true;
            break;
        }
    }
    FcConfigDestroy(system);
    if (!found)
        setenv("FONTCONFIG_FILE", config.c_str(), 0);
}

int run_engine(OloEngine* engine)
{
    const auto& launch = engine->launch;
    if (!Gpu::select(launch)) {
        ready(launch, false);
        return 1;
    }
    if (!Policy::loadShield(launch.bin))
        return 1;
    auto root = std::filesystem::path(launch.bin).parent_path();
    emojiFallback(root);
    auto directory = root / "lib/chromium";
    auto executable = (directory / "olo-browser-engine").string();
    char* argv[] = { executable.data(), nullptr };
    CefSettings settings;
    settings.command_line_args_disabled = true;
    settings.windowless_rendering_enabled = true;
    settings.log_severity = LOGSEVERITY_DISABLE;
    CefString(&settings.browser_subprocess_path) = (directory / "olo-cef").string();
    CefString(&settings.resources_dir_path) = directory.string();
    CefString(&settings.locales_dir_path) = (directory / "locales").string();
    CefString(&settings.accept_language_list) = launch.language;
    // Private workers receive a temporary directory for Chromium's own
    // files. Leaving cache_path empty keeps site data in memory.
    CefString(&settings.root_cache_path) = launch.profile;
    if (!launch.private_session)
        CefString(&settings.cache_path) = launch.profile;

    CefRefPtr<Chromium> app = new Chromium(launch);
    if (!CefInitialize(CefMainArgs(1, argv), settings, app, nullptr)) {
        int code = CefGetExitCode();
        return code ? code : 1;
    }
    int result = app->run();
    CefShutdown();
    return result;
}

}

extern "C" __attribute__((visibility("default"))) const OloApi* olo_browser_engine_v1()
{
    static constexpr OloApi api {
        sizeof(OloApi), 1, CEF_VERSION, "olo-chromium-v3", 7,
        open_engine, run_engine, [](OloEngine* engine) { delete engine; }
    };
    return &api;
}
