#pragma once
#include <Windows.h>
#include <Unknwn.h>
#include <cstdint>

struct WsmHost;
struct WsmCallbacks {
    uint32_t size = sizeof(WsmCallbacks);
    uint32_t version = 1;
    void* context{};
    // Called off the UI thread. Both native objects are borrowed for the
    // duration of the call. Retain with AddRef / CopyIcon if queuing them.
    // A null swap chain and zero dimensions request SetSwapChain(nullptr)
    // before device recovery. Do not destroy the panel on this call.
    bool (*bind)(void*, IUnknown*, unsigned width, unsigned height) noexcept;
    void (*cursor)(void*, HCURSOR) noexcept; // nullptr hides the cursor
};

extern "C" {
WsmHost* wsm_host_create(const WsmCallbacks*);
// One invocation per handle, on a background thread. The process environment
// supplies WSM_RUNTIME_DIR, WSM_DATA_DIR, WSM_DATA_KEY, WSM_GRAPHICS_CACHE
// and WSM_REIMS_DLL. The key is the volume serial and NTFS directory file ID.
// 0 reserved for confirmed guest shutdown, 1 worker error/unexpected exit,
// 2 forced stop, 3 bad configuration,
// 4 unavailable/locked volume, 5 display failure.
int wsm_host_run(WsmHost*);
void wsm_host_stop(WsmHost*); // request forced termination, does not wait
// Sticky observations for this boot only. 1 = Apple setup process ran,
// 2 = .AppleSetupDone observed on the locked Data volume. Neither proves login.
uint32_t wsm_host_setup(WsmHost const*);
// WM_* input relative to the visible desktop panel in physical pixels.
void wsm_host_input(WsmHost*, UINT, WPARAM, LPARAM, int width, int height);
// Caller supplies width * height * 4 writable bytes (max 1920 x 1080).
// Packed opaque BGRA, letterboxed. Returns 0 if unavailable or unchanged.
uint64_t wsm_host_preview(WsmHost*, uint8_t* bgra, uint32_t width, uint32_t height,
                          uint64_t lastFrame);
// Release only after run and all other calls have returned. Keep the DLL
// loaded for the lifetime of the guest process.
void wsm_host_destroy(WsmHost*);
}
