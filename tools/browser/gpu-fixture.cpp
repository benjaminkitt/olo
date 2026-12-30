// A Vulkan driver for a laptop with two GPUs and none of the hardware.
// gpu-check gives it to the engine. It describes the GPUs and refuses to
// open them, so Ladybird goes on to paint on the CPU. OLO_GPU_FIXTURE names
// what goes wrong while Browser looks for the desktop's GPU. Ladybird's own
// programs give another application name and never see it.
#include <vulkan/vulkan.h>
#include <vulkan/vk_icd.h>
#include <algorithm>
#include <cerrno>
#include <csignal>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dlfcn.h>
#include <fcntl.h>
#include <filesystem>
#include <iterator>
#include <poll.h>
#include <pthread.h>
#include <utility>
#include <sys/prctl.h>
#include <sys/ptrace.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

namespace {

struct Object {
    VK_LOADER_DATA loader { ICD_LOADER_MAGIC };
};

struct Gpu : Object {
    char const* name;
    VkPhysicalDeviceType type;
    uint32_t vendor;
    uint8_t device_uuid;
    uint8_t driver_uuid;
    int64_t card;
    int64_t render_node;
};

// Keep these in step with GPUS in gpu-check. Vulkan's loader also lists a
// discrete GPU first, so a lookup for the integrated one meets both.
Gpu gpus[] = {
    { {}, "Discrete", VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU, 0x10de, 0x33, 0x44, 0, 129 },
    { {}, "Integrated", VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU, 0x8086, 0x11, 0x22, 1, 128 },
};

// Whether this is Browser's lookup, and `wrong` is what goes wrong in it.
bool lookup = false;
pid_t unstarted_lookup = -1;

bool named(char const* wrong)
{
    auto const* name = getenv("OLO_GPU_FIXTURE");
    return name && strcmp(name, wrong) == 0;
}

bool goes(char const* wrong) { return lookup && named(wrong); }

bool in_worker() { return strcmp(program_invocation_short_name, "olo-browser-engine") == 0; }

// A number that no other open file has.
ino_t file_number(int file)
{
    struct stat about;
    return fstat(file, &about) < 0 ? 0 : about.st_ino;
}

// The socket whose first byte wasn't sent.
ino_t unstarted = 0;

// A lookup that never started has no answer to wait for.
void refuse_unstarted(pollfd const* files, nfds_t count)
{
    if (named("no start") && unstarted && count == 1 && file_number(files->fd) == unstarted) {
        fputs("Browser's worker waited for a lookup that never started\n", stderr);
        abort();
    }
}

[[maybe_unused]] auto const interrupted = [] {
    // A handler that does nothing still interrupts a wait.
    if (named("a signal"))
        signal(SIGUSR1, [](int) { });
    return true;
}();

// Whether /proc has this line for the worker.
bool worker_is(char const* line)
{
    char path[32];
    snprintf(path, sizeof(path), "/proc/%d/status", getppid());
    auto* status = fopen(path, "r");
    if (!status)
        abort();
    char text[8192];
    text[fread(text, 1, sizeof(text) - 1, status)] = 0;
    fclose(status);
    return strstr(text, line);
}

// Interrupts the worker's wait for this process. An answer sent before the
// worker has taken the signal would hide it.
void interrupt()
{
    while (!worker_is("\nState:\tS"))
        usleep(1000);
    kill(getppid(), SIGUSR1);
    while (!worker_is("\nShdPnd:\t0000000000000000\n"))
        usleep(1000);
}

// Vulkan's own function, not the one below that stands before it.
#define VULKAN(function) reinterpret_cast<PFN_##function>(dlsym(dlopen("libvulkan.so.1", RTLD_LAZY | RTLD_NOLOAD), #function))

// Nobody can reap this process, killed or not, until gpu-check opens the file
// that OLO_GPU_FIXTURE_HOLD names. A process stuck in the kernel is like that.
// Here a tracer holds on to it.
void hold()
{
    int attached[2];
    if (prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY) < 0 || pipe(attached) < 0)
        abort();
    if (fork() == 0) {
        // The answer's pipe is for the lookup alone to hold.
        close(STDIN_FILENO);
        // gpu-check can be stopped before it opens the file.
        alarm(300);
        if (ptrace(PTRACE_SEIZE, getppid(), nullptr, nullptr) < 0 || write(attached[1], "", 1) != 1)
            _exit(1);
        _exit(open(getenv("OLO_GPU_FIXTURE_HOLD"), O_RDONLY) < 0);
    }
    close(attached[1]);
    char byte;
    if (read(attached[0], &byte, 1) != 1)
        abort();
}

Gpu const& gpu(VkPhysicalDevice device) { return *reinterpret_cast<Gpu*>(device); }

template<typename T>
VkResult fill(T const* items, uint32_t available, uint32_t* count, T* out)
{
    if (!out) {
        *count = available;
        return VK_SUCCESS;
    }
    *count = std::min(*count, available);
    std::copy_n(items, *count, out);
    return *count < available ? VK_INCOMPLETE : VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL create_instance(VkInstanceCreateInfo const* create, VkAllocationCallbacks const*, VkInstance* out)
{
    lookup = create->pApplicationInfo && strcmp(create->pApplicationInfo->pApplicationName, "Browser") == 0;
    if (lookup)
        fprintf(stderr, "Browser's lookup %d loaded a driver\n", getpid());
    if (goes("a crash"))
        abort();
    if (goes("a signal"))
        interrupt();
    // The answer goes out where the worker's socket came in.
    if (goes("half an answer") || goes("a long answer") || goes("an open answer")) {
        char answer[3 * VK_UUID_SIZE];
        memset(answer, 0x11, sizeof(answer));
        ssize_t size = goes("half an answer") ? VK_UUID_SIZE : 2 * VK_UUID_SIZE;
        if (goes("a long answer"))
            size = sizeof(answer);
        if (write(STDIN_FILENO, answer, size) != size)
            abort();
        while (goes("an open answer"))
            pause();
        _exit(0);
    }
    if (goes("no answer") || goes("a closed answer")) {
        hold();
        if (goes("a closed answer"))
            close(STDIN_FILENO);
        while (true)
            pause();
    }
    *out = reinterpret_cast<VkInstance>(new Object);
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL destroy_instance(VkInstance instance, VkAllocationCallbacks const*)
{
    delete reinterpret_cast<Object*>(instance);
}

VKAPI_ATTR VkResult VKAPI_CALL instance_extensions(char const*, uint32_t* count, VkExtensionProperties*)
{
    *count = 0;
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL physical_devices(VkInstance, uint32_t* count, VkPhysicalDevice* out)
{
    VkPhysicalDevice devices[std::size(gpus)];
    std::transform(std::begin(gpus), std::end(gpus), devices, [](Gpu& gpu) { return reinterpret_cast<VkPhysicalDevice>(&gpu); });
    return fill(devices, std::size(devices), count, out);
}

VKAPI_ATTR VkResult VKAPI_CALL device_extensions(VkPhysicalDevice, char const*, uint32_t* count, VkExtensionProperties* out)
{
    static constexpr VkExtensionProperties extensions[] = {
        { VK_KHR_SWAPCHAIN_EXTENSION_NAME, VK_KHR_SWAPCHAIN_SPEC_VERSION },
        { VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME, VK_EXT_PHYSICAL_DEVICE_DRM_SPEC_VERSION },
    };
    return fill(extensions, std::size(extensions), count, out);
}

VKAPI_ATTR void VKAPI_CALL properties(VkPhysicalDevice device, VkPhysicalDeviceProperties* out)
{
    *out = {};
    out->apiVersion = VK_API_VERSION_1_3;
    out->vendorID = gpu(device).vendor;
    out->deviceType = gpu(device).type;
    strcpy(out->deviceName, gpu(device).name);
}

VKAPI_ATTR void VKAPI_CALL properties2(VkPhysicalDevice device, VkPhysicalDeviceProperties2* out)
{
    properties(device, &out->properties);
    for (auto* next = static_cast<VkBaseOutStructure*>(out->pNext); next; next = next->pNext) {
        if (next->sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES) {
            auto& id = *reinterpret_cast<VkPhysicalDeviceIDProperties*>(next);
            memset(id.deviceUUID, gpu(device).device_uuid, VK_UUID_SIZE);
            memset(id.driverUUID, gpu(device).driver_uuid, VK_UUID_SIZE);
        } else if (next->sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT) {
            auto& drm = *reinterpret_cast<VkPhysicalDeviceDrmPropertiesEXT*>(next);
            drm.hasPrimary = drm.hasRender = VK_TRUE;
            drm.primaryMajor = drm.renderMajor = 226;
            drm.primaryMinor = gpu(device).card;
            drm.renderMinor = gpu(device).render_node;
        }
    }
}

VKAPI_ATTR void VKAPI_CALL features(VkPhysicalDevice, VkPhysicalDeviceFeatures* out) { *out = {}; }
VKAPI_ATTR void VKAPI_CALL features2(VkPhysicalDevice, VkPhysicalDeviceFeatures2* out) { out->features = {}; }
VKAPI_ATTR void VKAPI_CALL format(VkPhysicalDevice, VkFormat, VkFormatProperties* out) { *out = {}; }
VKAPI_ATTR void VKAPI_CALL format2(VkPhysicalDevice, VkFormat, VkFormatProperties2* out) { out->formatProperties = {}; }
VKAPI_ATTR void VKAPI_CALL memory(VkPhysicalDevice, VkPhysicalDeviceMemoryProperties* out) { *out = {}; }
VKAPI_ATTR void VKAPI_CALL memory2(VkPhysicalDevice, VkPhysicalDeviceMemoryProperties2* out) { out->memoryProperties = {}; }
VKAPI_ATTR void VKAPI_CALL queues(VkPhysicalDevice, uint32_t* count, VkQueueFamilyProperties*) { *count = 0; }
VKAPI_ATTR void VKAPI_CALL queues2(VkPhysicalDevice, uint32_t* count, VkQueueFamilyProperties2*) { *count = 0; }
VKAPI_ATTR VkResult VKAPI_CALL image_format(VkPhysicalDevice, VkFormat, VkImageType, VkImageTiling, VkImageUsageFlags, VkImageCreateFlags, VkImageFormatProperties*) { return VK_ERROR_FORMAT_NOT_SUPPORTED; }
VKAPI_ATTR VkResult VKAPI_CALL image_format2(VkPhysicalDevice, VkPhysicalDeviceImageFormatInfo2 const*, VkImageFormatProperties2*) { return VK_ERROR_FORMAT_NOT_SUPPORTED; }
VKAPI_ATTR void VKAPI_CALL sparse(VkPhysicalDevice, VkFormat, VkImageType, VkSampleCountFlagBits, VkImageUsageFlags, VkImageTiling, uint32_t* count, VkSparseImageFormatProperties*) { *count = 0; }
VKAPI_ATTR VkResult VKAPI_CALL create_device(VkPhysicalDevice, VkDeviceCreateInfo const*, VkAllocationCallbacks const*, VkDevice*) { return VK_ERROR_INITIALIZATION_FAILED; }
VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL device_function(VkDevice, char const*) { return nullptr; }

PFN_vkVoidFunction function(char const* name)
{
    static struct {
        char const* name;
        PFN_vkVoidFunction function;
    } const functions[] = {
#define FUNCTION(vulkan, ours) { #vulkan, reinterpret_cast<PFN_vkVoidFunction>(static_cast<PFN_##vulkan>(ours)) }
        FUNCTION(vkCreateInstance, create_instance),
        FUNCTION(vkDestroyInstance, destroy_instance),
        FUNCTION(vkEnumerateInstanceExtensionProperties, instance_extensions),
        FUNCTION(vkEnumeratePhysicalDevices, physical_devices),
        FUNCTION(vkEnumerateDeviceExtensionProperties, device_extensions),
        FUNCTION(vkGetPhysicalDeviceProperties, properties),
        FUNCTION(vkGetPhysicalDeviceProperties2, properties2),
        FUNCTION(vkGetPhysicalDeviceFeatures, features),
        FUNCTION(vkGetPhysicalDeviceFeatures2, features2),
        FUNCTION(vkGetPhysicalDeviceFormatProperties, format),
        FUNCTION(vkGetPhysicalDeviceFormatProperties2, format2),
        FUNCTION(vkGetPhysicalDeviceMemoryProperties, memory),
        FUNCTION(vkGetPhysicalDeviceMemoryProperties2, memory2),
        FUNCTION(vkGetPhysicalDeviceQueueFamilyProperties, queues),
        FUNCTION(vkGetPhysicalDeviceQueueFamilyProperties2, queues2),
        FUNCTION(vkGetPhysicalDeviceImageFormatProperties, image_format),
        FUNCTION(vkGetPhysicalDeviceImageFormatProperties2, image_format2),
        FUNCTION(vkGetPhysicalDeviceSparseImageFormatProperties, sparse),
        FUNCTION(vkCreateDevice, create_device),
        FUNCTION(vkGetDeviceProcAddr, device_function),
#undef FUNCTION
    };
    for (auto const& entry : functions) {
        if (strcmp(entry.name, name) == 0)
            return entry.function;
    }
    return nullptr;
}

}

extern "C" {

__attribute__((visibility("default"))) VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL vk_icdGetInstanceProcAddr(VkInstance, char const* name)
{
    return function(name);
}

__attribute__((visibility("default"))) VKAPI_ATTR VkResult VKAPI_CALL vk_icdNegotiateLoaderICDInterfaceVersion(uint32_t* version)
{
    *version = std::min(*version, 5u);
    return VK_SUCCESS;
}

// Vulkan's loader keeps a driver's answers to itself, so for some faults
// gpu-check also preloads this library. These functions then stand between
// Browser's lookup and the real ones.

// A length that is one short or 0, as if the list grew before it was read.
__attribute__((visibility("default"))) VKAPI_ATTR VkResult VKAPI_CALL vkEnumeratePhysicalDevices(VkInstance instance, uint32_t* count, VkPhysicalDevice* out)
{
    static bool early = true;
    auto result = VULKAN(vkEnumeratePhysicalDevices)(instance, count, out);
    if ((goes("a late card") || goes("late cards")) && std::exchange(early, false))
        *count = goes("a late card") ? *count - 1 : 0;
    return result;
}

__attribute__((visibility("default"))) VKAPI_ATTR VkResult VKAPI_CALL vkEnumerateDeviceExtensionProperties(VkPhysicalDevice device, char const* layer, uint32_t* count, VkExtensionProperties* out)
{
    static bool early = true;
    VkPhysicalDeviceProperties about;
    VULKAN(vkGetPhysicalDeviceProperties)(device, &about);
    bool integrated = about.deviceType == VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU;
    // One card says that it failed, with a length that looks right. The other
    // has a length just past the longest the adapter takes, and no error. Each
    // must be left there. To ask it for the list ends the lookup.
    if ((goes("a failed card") || goes("an endless card")) && !integrated) {
        if (out) {
            fputs("Browser's lookup asked the bad card for its list\n", stderr);
            _exit(1);
        }
        fputs("Browser's lookup met the bad card\n", stderr);
        *count = goes("a failed card") ? 4 : 4097;
        return goes("a failed card") ? VK_ERROR_OUT_OF_HOST_MEMORY : VK_SUCCESS;
    }
    auto result = VULKAN(vkEnumerateDeviceExtensionProperties)(device, layer, count, out);
    if ((goes("a late extension") || goes("late extensions")) && integrated && std::exchange(early, false))
        *count = goes("a late extension") ? *count - 1 : 0;
    return result;
}

// The worker must have one thread here, since its lookup goes on to load
// drivers. For one case it ends before the lookup can ask to end with it.
__attribute__((visibility("default"))) pid_t fork()
{
    if (in_worker() && std::distance(std::filesystem::directory_iterator("/proc/self/task"), {}) != 1) {
        fputs("Browser's worker had more than one thread at its fork\n", stderr);
        abort();
    }
    auto parent = getpid();
    auto child = reinterpret_cast<pid_t (*)()>(dlsym(RTLD_NEXT, "fork"))();
    if (child > 0 && in_worker() && named("no thread") && unstarted_lookup == -1)
        unstarted_lookup = child;
    if (child == 0 && in_worker() && named("an ended worker")) {
        kill(parent, SIGKILL);
        while (getppid() == parent)
            usleep(1000);
    }
    return child;
}

// The worker's first thread is the one that waits for its lookup to end.
__attribute__((visibility("default"))) int pthread_create(pthread_t* thread, pthread_attr_t const* attributes, void* (*start)(void*), void* argument) noexcept
{
    static bool first = true;
    if (in_worker() && named("no thread") && std::exchange(first, false)) {
        fprintf(stderr, "Browser's lookup %d has no reaper\n", unstarted_lookup);
        return EAGAIN;
    }
    return reinterpret_cast<decltype(&pthread_create)>(dlsym(RTLD_NEXT, "pthread_create"))(thread, attributes, start, argument);
}

// The first byte that the worker sends is the one that starts its lookup.
__attribute__((visibility("default"))) ssize_t send(int socket, void const* bytes, size_t length, int flags)
{
    static bool first = true;
    if (in_worker() && (named("no start") || named("an interrupted start")) && std::exchange(first, false)) {
        unstarted = file_number(socket);
        errno = named("no start") ? ENOMEM : EINTR;
        return -1;
    }
    return reinterpret_cast<decltype(&send)>(dlsym(RTLD_NEXT, "send"))(socket, bytes, length, flags);
}

__attribute__((visibility("default"))) int poll(pollfd* files, nfds_t count, int timeout)
{
    refuse_unstarted(files, count);
    return reinterpret_cast<decltype(&poll)>(dlsym(RTLD_NEXT, "poll"))(files, count, timeout);
}

// A build with _FORTIFY_SOURCE calls this one instead.
__attribute__((visibility("default"))) int __poll_chk(pollfd* files, nfds_t count, int timeout, size_t size)
{
    refuse_unstarted(files, count);
    return reinterpret_cast<int (*)(pollfd*, nfds_t, int, size_t)>(dlsym(RTLD_NEXT, "__poll_chk"))(files, count, timeout, size);
}

// The lookup's number must still be its own when the worker kills it, also if
// it has ended by itself. Wait for that end, and leave the child as it is.
__attribute__((visibility("default"))) int kill(pid_t process, int signal) noexcept
{
    // This child can leave only when the worker closes its start socket.
    if (signal == SIGKILL && process > 0 && process == unstarted_lookup && in_worker()) {
        errno = EPERM;
        return -1;
    }
    siginfo_t ended;
    if (in_worker() && named("ignored children") && signal == SIGKILL && waitid(P_PID, process, &ended, WEXITED | WNOWAIT) < 0) {
        fputs("Browser's worker killed a process that is no longer its child\n", stderr);
        abort();
    }
    return reinterpret_cast<decltype(&kill)>(dlsym(RTLD_NEXT, "kill"))(process, signal);
}

}
