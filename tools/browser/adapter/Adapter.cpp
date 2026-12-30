// Ladybird's UI endpoint runs on its own looper in olo-browser-engine.
// Only Hub spawns renderers. The kit keeps the display connection.
#include "Engine.h"
#include <AK/Hex.h>
#include <math.h>
#include <AK/JsonArray.h>
#include <AK/JsonObject.h>
#include <AK/JsonValue.h>
#include <AK/LexicalPath.h>
#include <AK/Memory.h>
#include <AK/Random.h>
#include <AK/StringBuilder.h>
#include <AK/Time.h>
#include <Hub/HubClientEndpoint.h>
#include <Hub/HubServerEndpoint.h>
#include <LibCore/EventLoop.h>
#include <LibCore/Notifier.h>
#include <LibCore/Process.h>
#include <LibCore/System.h>
#include <LibGfx/Bitmap.h>
#include <LibGfx/ShareableBitmap.h>
#include <LibGfx/SystemTheme.h>
#include <LibGfx/VulkanContext.h>
#include <LibIPC/ConnectionToServer.h>
#include <LibIPC/Encoder.h>
#include <LibURL/Origin.h>
#include <LibURL/Parser.h>
#include <LibWebCommon/Page/ViewportIsFullscreen.h>
#include <LibWebCommon/UIEvents/PhysicalKey.h>
#include <LibWebView/NotificationAttribution.h>
#include <LibWebView/PageBackingStores.h>
#include <LibWebView/Utilities.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef USE_VULKAN_DMABUF_IMAGES
#    error "Olo Browser requires Vulkan DMA-BUF support. Run tools/browser/build-engine --check-deps on the native builder."
#endif

// stage-engine checks the linked library before signing, including
// when a newer CMake cache sits next to an older binary.
[[gnu::used, gnu::retain]] static constexpr char s_adapter_inputs[] = "olo-browser-dmabuf:" OLO_ADAPTER_SHA256;

struct OloEngine {
    explicit OloEngine(OloLaunch const& launch)
        : options(launch)
    {
    }

    void post(JsonObject event, ReadonlySpan<int> files = {})
    {
        auto json = event.serialized();
        if (options.event(options.context, json.bytes_as_string_view().characters_without_null_termination(), json.bytes().size(), files.data(), files.size()) != 0)
            loop.quit(2);
    }

    ErrorOr<int> drive();
    OloLaunch const& options;
    Hub::UIInfo info {};
    Core::EventLoop loop;
};

namespace {

struct Page {
    AK_ALLOC_WITH_KMALLOC;
    JsonObject identity;
    WebView::PageBackingStores stores;
    HashMap<u64, WebView::PermissionPromptRequest> permissions;
    Optional<URL::Origin> origin;
    Gfx::IntSize viewport;
    u64 page_id { 0 };
    u64 installation { 0 };
    u64 file_request { 0 };
    bool file_multiple { false };
    bool shown { true };
    bool bound { false };
    // Hub sends the current document's state just before its commit.
    // A child can receive both while Browser is still opening its tab.
    bool committed_before_binding { false };
    u64 unbound_document_space { 0 };
    u64 unbound_document_serial { 0 };
    bool redisplay { false };
    u64 player_owner { 0 };
    bool closing { false };
};

class Connection final
    : public IPC::ConnectionToServer<HubClientEndpoint, HubServerEndpoint>
    , public HubClientEndpoint {
    C_OBJECT_ABSTRACT(Connection)

public:
    Connection(OloEngine& engine, NonnullOwnPtr<IPC::Transport> transport)
        : IPC::ConnectionToServer<HubClientEndpoint, HubServerEndpoint>(*this, move(transport))
        , m_engine(engine)
    {
    }

    void receive();
    void report_download(Hub::DownloadState const&, bool restored);

private:
    virtual void die() override { m_engine.loop.quit(3); }
    void send_event(StringView kind, u64 view, JsonObject data = {}, ReadonlySpan<int> files = {})
    {
        data.set("type"sv, kind);
        if (view != 0) {
            auto page = m_pages.get(view);
            if (!page.has_value())
                return;
            if (!page.value()->bound) {
                auto& child = *page.value();
                if (kind == "state"sv) {
                    auto space = data.get_u64("document_space"sv).value_or(0);
                    auto serial = data.get_u64("document_serial"sv).value_or(0);
                    if (child.unbound_document_space != space || child.unbound_document_serial != serial)
                        child.committed_before_binding = false;
                    child.unbound_document_space = space;
                    child.unbound_document_serial = serial;
                } else if (kind == "view_top_level_navigation_commit"sv) {
                    child.committed_before_binding = true;
                }
                return;
            }
            data.set("id"sv, page.value()->identity);
            data.set("view"sv, view);
        }
        m_engine.post(move(data), files);
    }

    ErrorOr<void> dispatch(JsonObject const&, Vector<IPC::File>);
    void attach_player(u64, u64, JsonObject const&, Gfx::IntSize, double);
    void files_chosen(u64, u64, JsonObject const&, Vector<IPC::File>);
    u64 m_next_file_request { 0 };
    void state_changed(u64, Hub::ViewState const&);
    void publish(u64, i32, Gfx::IntRect);
    void relinquish(Page const&, i32);
    void redisplay(u64, Page&);

    // Hub owns new browsing contexts. Hold their navigation descriptors
    // here until the window has assigned the tab a permanent identity.
    struct Related {
        u64 view { 0 };
        Optional<Web::HTML::PreparedNavigationDescriptor> navigation;
    };
    void offer(Related, u64 source, bool active, bool window);
    void reject(Related const&);
    u64 m_next_related { 0 };
    HashMap<u64, Related> m_related;
    OloEngine& m_engine;
    Core::AnonymousBuffer m_system_theme;
    Vector<String> m_theme_exceptions;
    HashMap<u64, NonnullOwnPtr<Page>> m_pages;
    u64 m_installation { 0 };
    struct Lease {
        u64 view;
        u64 installation;
        u64 page;
        i32 bitmap;
        bool replaced;
    };
    HashMap<u64, Lease> m_leases;
    u64 m_next_lease { 0 };

#include "HubEvents.inc"
};

#include "History.inc"
#include "Frames.inc"
#include "Related.inc"
#include "Player.inc"
#include "Files.inc"
#include "Notifications.inc"
#include "Commands.inc"

void Connection::receive()
{
    // Match wire::LIMIT, including escaped clipboard text.
    char bytes[96 * 1024];
    alignas(cmsghdr) char ancillary[CMSG_SPACE(128 * sizeof(int))];
    struct iovec iov { bytes, sizeof(bytes) };
    struct msghdr message {};
    message.msg_iov = &iov;
    message.msg_iovlen = 1;
    message.msg_control = ancillary;
    message.msg_controllen = sizeof(ancillary);
    auto n = recvmsg(m_engine.options.command_fd, &message, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
    if (n == -1 && (errno == EINTR || errno == EAGAIN))
        return;
    Vector<IPC::File> files;
    if (n >= 0) {
        for (auto* header = CMSG_FIRSTHDR(&message); header; header = CMSG_NXTHDR(&message, header)) {
            if (header->cmsg_level != SOL_SOCKET || header->cmsg_type != SCM_RIGHTS || header->cmsg_len < CMSG_LEN(0))
                continue;
            auto* fds = reinterpret_cast<int const*>(CMSG_DATA(header));
            auto count = (header->cmsg_len - CMSG_LEN(0)) / sizeof(int);
            for (size_t i = 0; i < count; ++i)
                files.append(IPC::File::adopt_fd(fds[i]));
        }
    }
    if (n <= 0 || (message.msg_flags & (MSG_TRUNC | MSG_CTRUNC))) {
        m_engine.loop.quit(n == 0 ? 0 : 4);
        return;
    }
    auto command = JsonValue::from_string(StringView(bytes, static_cast<size_t>(n)));
    secure_zero(bytes, static_cast<size_t>(n));
    if (command.is_error() || !command.value().is_object()) {
        m_engine.loop.quit(4);
        return;
    }
    auto const& request = command.value().as_object();
    if (auto result = dispatch(request, move(files)); result.is_error()) {
        JsonObject failure;
        failure.set("type"sv, "error"sv);
        if (auto identity = request.get_object("id"sv); identity.has_value())
            failure.set("id"sv, identity.value());
        failure.set("message"sv, result.error().string_literal());
        m_engine.post(move(failure));
    }
}

#include "PresentationGpu.inc"

}

ErrorOr<int> OloEngine::drive()
{
    // The worker waits for Hub even on a software desktop. An inherited
    // SIG_IGN would let the kernel reap Hub or the GPU lookup first.
    struct sigaction waitable {};
    waitable.sa_handler = SIG_DFL;
    sigemptyset(&waitable.sa_mask);
    if (sigaction(SIGCHLD, &waitable, nullptr) < 0)
        return Error::from_errno(errno);

    WebView::platform_init(ByteString(options.bin));
    auto hub_paths = TRY(WebView::get_paths_for_helper_process("ladybird-hub"sv));
    auto const& path = hub_paths.first();
    TRY(Core::System::access(path, X_OK));
    info.interface_color_scheme = options.dark ? Web::CSS::PreferredColorScheme::Dark : Web::CSS::PreferredColorScheme::Light;
    info.has_location_source = true;
    info.has_spell_checker = options.spelling && !options.private_session;
    info.supports_private_browsing_windows = true;
    info.supports_picture_in_picture = true;
    info.reports_scroll_momentum = true;
    info.supports_selection_clipboard = false;
    info.preferred_languages.append(TRY(String::from_utf8(StringView(options.language, strlen(options.language)))));
    for (size_t i = 0; i < options.modifier_count; ++i)
        info.presentation_drm_format_modifiers.append(options.modifiers[i]);
    if (options.gpu_device && options.modifier_count) {
        info.presentation_gpu_device = presentation_gpu(options.gpu_device);
        if (!info.presentation_gpu_device.has_value())
            warnln("Vulkan did not find the desktop's GPU ({}:{}), so Ladybird chooses one", major(options.gpu_device), minor(options.gpu_device));
    }

    IPC::MessageBuffer buffer;
    IPC::Encoder encoder { buffer };
    TRY(encoder.encode(info));
    Vector<ByteString> args;
    args.append(ByteString::formatted("--ui-info={}", encode_hex(buffer.data().span())));
    args.append(ByteString::formatted("--ui-pid={}", Core::System::getpid()));
    args.append(ByteString::formatted("--profile-path={}", options.profile));
    args.append(ByteString::formatted("--content-blocker-list={}/../share/Browser/Shield.txt", options.bin));
    args.append(ByteString::formatted("--web-content-memory-limit={}", options.memory_limit_mib));
    if (getenv("OLO_BROWSER_SYNTHETIC_INPUTS"))
        args.append("--synthetic-capture-inputs"sv);
    if (!options.modifier_count)
        args.append("--force-cpu-painting"sv);

    auto sockets = TRY(Core::System::socketpair(AF_LOCAL, SOCK_STREAM | SOCK_CLOEXEC, 0));
    Core::ProcessSpawnOptions spawn {
        .name = "ladybird-hub"sv,
        .executable = path,
        .arguments = args,
    };
    spawn.inherited_handles.append({ "ipc"sv, sockets[1] });
    auto hub = TRY(Core::Process::spawn(spawn));
    sockets[1].close();
    auto connection = adopt_ref(*new Connection(*this, TRY(IPC::Transport::adopt_socket(move(sockets[0])))));
    auto initial = connection->try_initialize();
    if (initial.is_error()) {
        connection->shutdown();
        TRY(hub.wait_for_termination());
        return Error::from_string_literal("Hub could not open this profile");
    }
    auto state = initial.release_value();
    if (state.sandbox_is_disabled) {
        connection->shutdown();
        TRY(hub.wait_for_termination());
        return Error::from_string_literal("Hub started without its sandbox");
    }
    connection->async_ui_did_start();
    JsonObject ready;
    ready.set("type"sv, "ready"sv);
    ready.set("hub"sv, hub.pid());
    ready.set("gpu"sv, state.gpu_painting_enabled);
    post(move(ready));
    for (auto const& download : state.downloads)
        connection->report_download(download, true);
    auto commands = Core::Notifier::construct(options.command_fd, Core::Notifier::Type::Read);
    commands->on_activation = [&] { connection->receive(); };
    int status = loop.exec();
    commands->set_enabled(false);
    connection->shutdown();
    TRY(hub.wait_for_termination());
    return status;
}

static OloEngine* start_engine(OloLaunch const* launch)
{
    if (!launch || launch->size != sizeof(OloLaunch) || launch->command_fd < 0 || !launch->event
        || !launch->profile || !launch->bin || !launch->language || !launch->memory_limit_mib || launch->modifier_count > 256
        || (launch->modifier_count && !launch->modifiers))
        return nullptr;
    return new OloEngine(*launch);
}

static int run_engine(OloEngine* engine)
{
    auto result = engine->drive();
    if (result.is_error()) {
        warnln("Browser could not run Ladybird: {}", result.error());
        return 1;
    }
    return result.value();
}

extern "C" __attribute__((visibility("default"))) OloApi const* olo_browser_engine_v1()
{
    static constexpr OloApi api {
        sizeof(OloApi), 1, OLO_LADYBIRD_REVISION, OLO_HUB_SHA256,
        7,
        start_engine, run_engine, [](OloEngine* engine) { delete engine; }
    };
    return &api;
}
