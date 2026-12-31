# GPU resets after low-priority jobs waited to start under load

This draft for the Intel xe maintainers has not been sent. The
[Olo development guide](../HACKING.md) records the measurements
from November 20, 2026.

## [drm/xe] Timeouts on jobs that have not started

We recorded 15 GPU resets on a system running Linux 7.2 with the
Intel xe driver, GuC scheduling and Mesa’s Iris and ANV drivers.
Olo’s graphics tests had about a dozen headless Wayland desktops
drawing at once. Their compositors requested low EGL priority.

Each time, the first timeout concerned a job that a headless
compositor had submitted but that the GPU had not started. The
desktop froze for seconds. Other applications lost their Vulkan
devices and restarted. The dump examined at the time showed no
hung job or full channel.

In a separate test, one client at normal priority kept the GPU busy
for two seconds. We timed a small OpenGL ES draw through fence
completion. A draw that usually took about 0.2 ms took up to
2,012 ms at low priority and 12 ms at normal priority. This test
measured delay only.

Our reading of `check_timeout()` in `xe_guc_submit.c` suggests that a
job still waiting to start after five seconds can trigger a reset.
Can the driver distinguish priority starvation from a scheduling
failure when other queues are making progress?

We stopped requesting low priority and moved Olo’s desktop tests
to software rendering. We have no reproduction on a current kernel.
The incident notes lack the PCI ID for that run, exact kernel build,
GuC and Mesa versions, and a trace of the other queues at timeout.
