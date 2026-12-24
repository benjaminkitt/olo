// Vulkan is asked for a list twice: for its length, and then for what is in
// it. The list can grow in between, also from nothing, so offer room for one
// more and ask again if that is too little. A card whose driver fails has none.
// Drivers list a few hundred extensions. A length far beyond that is wrong,
// and room for it could take all of the computer's memory.
template<typename T, typename Ask>
static Vector<T> vulkan_list(Ask ask)
{
    constexpr u32 longest = 4096;
    Vector<T> list;
    for (int attempt = 0; attempt < 5; ++attempt) {
        u32 count = 0;
        if (ask(&count, nullptr) != VK_SUCCESS || count > longest)
            return {};
        list.resize(static_cast<size_t>(count) + 1);
        count = static_cast<u32>(list.size());
        auto result = ask(&count, list.data());
        if ((result != VK_SUCCESS && result != VK_INCOMPLETE) || count > list.size())
            return {};
        list.shrink(count);
        if (result == VK_SUCCESS)
            break;
    }
    return list;
}

// The desktop names its GPU by a DRM device number. Ladybird's processes name
// one by the UUIDs that its Vulkan driver gives. This matches the two, as
// Ladybird's Qt UI does.
static Optional<Gfx::GpuDeviceIdentity> find_presentation_gpu(dev_t gpu)
{
    VkApplicationInfo application {};
    application.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    application.pApplicationName = "Browser";
    application.apiVersion = VK_API_VERSION_1_1;
    VkInstanceCreateInfo create {};
    create.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    create.pApplicationInfo = &application;
    VkInstance instance = VK_NULL_HANDLE;
    if (vkCreateInstance(&create, nullptr, &instance) != VK_SUCCESS)
        return {};

    auto devices = vulkan_list<VkPhysicalDevice>([&](u32* count, VkPhysicalDevice* list) {
        return vkEnumeratePhysicalDevices(instance, count, list);
    });
    for (auto* device : devices) {
        auto extensions = vulkan_list<VkExtensionProperties>([&](u32* count, VkExtensionProperties* list) {
            return vkEnumerateDeviceExtensionProperties(device, nullptr, count, list);
        });
        // A software driver has no DRM device.
        if (!any_of(extensions, [](auto const& extension) { return strcmp(extension.extensionName, VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME) == 0; }))
            continue;
        VkPhysicalDeviceDrmPropertiesEXT drm {};
        drm.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT;
        VkPhysicalDeviceProperties2 properties {};
        properties.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
        properties.pNext = &drm;
        vkGetPhysicalDeviceProperties2(device, &properties);
        // The compositor can name either the card or its render node.
        if ((drm.hasPrimary && makedev(drm.primaryMajor, drm.primaryMinor) == gpu)
            || (drm.hasRender && makedev(drm.renderMajor, drm.renderMinor) == gpu))
            return Gfx::gpu_device_identity_of(device);
    }
    return {};
}

struct Reaping {
    pid_t child;
    int release;
};

// Waits for one child to end. A child that is stuck in a driver ends only when
// the kernel lets it go, so this has a thread of its own. The child keeps its
// number until it is reaped, so the worker must be done with that number first.
static void* reap(void* argument)
{
    auto* reaping = static_cast<Reaping*>(argument);
    auto [child, release] = *reaping;
    delete reaping;
    // The worker writes nothing. It closes its end.
    char byte;
    while (::read(release, &byte, 1) < 0 && errno == EINTR) { }
    ::close(release);
    while (::waitpid(child, nullptr, 0) < 0 && errno == EINTR) { }
    return nullptr;
}

// Starts that thread. Closing the pipe that this gives lets go of the child.
static ErrorOr<Core::Handle> start_reaper(pid_t child)
{
    auto pipe = TRY(Core::System::pipe2(O_CLOEXEC));
    // The worker's own thread takes the signals.
    sigset_t all;
    sigset_t before;
    sigfillset(&all);
    pthread_sigmask(SIG_SETMASK, &all, &before);
    pthread_t thread;
    auto* reaping = new Reaping { child, pipe[0].fd() };
    auto failed = pthread_create(&thread, nullptr, reap, reaping);
    pthread_sigmask(SIG_SETMASK, &before, nullptr);
    if (failed) {
        delete reaping;
        return Error::from_errno(failed);
    }
    pthread_detach(thread);
    (void)pipe[0].release();
    return move(pipe[1]);
}

// Vulkan loads the driver of every GPU to list them. One whose card has failed
// can crash or never return, so a child process looks and this waits ten
// seconds for it at most. No driver stays loaded here. Call this while the
// worker has a single thread. With more of them, one could hold a lock during
// the fork that loading a driver in the child then waits for.
static Optional<Gfx::GpuDeviceIdentity> presentation_gpu(dev_t gpu)
{
    auto opened = Core::System::socketpair(AF_LOCAL, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (opened.is_error())
        return {};
    auto sockets = opened.release_value();
    // A program can start with this signal ignored. The kernel then reaps each
    // child as it ends, and another process can get its number.
    struct sigaction waitable {};
    waitable.sa_handler = SIG_DFL;
    if (sigaction(SIGCHLD, &waitable, nullptr) < 0)
        return {};
    auto parent = getpid();
    auto child = fork();
    if (child < 0)
        return {};
    if (child == 0) {
        // The worker can have ended before the first call took effect.
        if (prctl(PR_SET_PDEATHSIG, static_cast<unsigned long>(SIGKILL), 0ul, 0ul, 0ul) < 0 || getppid() != parent)
            _exit(1);
        // Browser waits for the last copy of its socket to close. Take the
        // socket's place and close the rest, in case the driver hangs.
        if (dup2(sockets[1].fd(), STDIN_FILENO) < 0 || close_range(3, ~0u, 0) < 0)
            _exit(1);
        // Load no driver before the worker has a thread to reap this process.
        char start;
        ssize_t length;
        do {
            length = ::read(STDIN_FILENO, &start, 1);
        } while (length < 0 && errno == EINTR);
        if (length != 1)
            _exit(1);
        // A crash here isn't the engine's, so don't report it as one.
        for (int signal : { SIGABRT, SIGBUS, SIGFPE, SIGILL, SIGSEGV })
            ::signal(signal, SIG_DFL);
        auto identity = find_presentation_gpu(gpu);
        if (!identity.has_value())
            _exit(0);
        auto written = ::write(STDIN_FILENO, identity->bytes.data(), identity->bytes.size());
        _exit(written == static_cast<ssize_t>(identity->bytes.size()) ? 0 : 1);
    }
    sockets[1].close();
    auto reaper = start_reaper(child);
    if (reaper.is_error()) {
        // The child still waits for its start, so it ends at once.
        (void)::kill(child, SIGKILL);
        while (::waitpid(child, nullptr, 0) < 0 && errno == EINTR) { }
        return {};
    }
    ssize_t started;
    do {
        started = ::send(sockets[0].fd(), "", 1, MSG_NOSIGNAL);
    } while (started < 0 && errno == EINTR);
    // The device's UUID and the driver's. The byte over shows a longer answer.
    constexpr size_t expected = 2 * VK_UUID_SIZE;
    Array<u8, expected + 1> bytes;
    size_t size = 0;
    bool ended = false;
    // Waking a card that sleeps took a driver over two seconds.
    auto deadline = MonotonicTime::now() + AK::Duration::from_seconds(10);
    while (started == 1 && size < bytes.size()) {
        auto left = max(static_cast<i64>(0), (deadline - MonotonicTime::now()).to_milliseconds());
        pollfd answer { .fd = sockets[0].fd(), .events = POLLIN, .revents = 0 };
        auto ready = ::poll(&answer, 1, static_cast<int>(left));
        if (ready < 0 && errno == EINTR)
            continue;
        if (ready <= 0)
            break;
        auto length = ::read(sockets[0].fd(), bytes.data() + size, bytes.size() - size);
        if (length < 0 && errno == EINTR)
            continue;
        ended = length == 0;
        if (length <= 0)
            break;
        size += length;
    }
    (void)::kill(child, SIGKILL);
    reaper.value().close();
    if (!ended || size != expected)
        return {};
    Gfx::GpuDeviceIdentity identity;
    identity.bytes.append(bytes.data(), size);
    return identity;
}
