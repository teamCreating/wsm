#include "Preflight.h"
#include "SessionChannel.h"

#include <d3d12.h>
#include <dxgi1_4.h>
#include <wrl/client.h>
#include <winrt/Windows.Data.Json.h>

namespace wsm {
namespace {
using Microsoft::WRL::ComPtr;
namespace fs = std::filesystem;

// Minimum supported logical desktop at 1x. These are lower bounds for the
// actual BGRA surfaces, not estimates of total macOS working set or VRAM.
constexpr UINT width = 1024, height = 640;
constexpr UINT64 plane = UINT64{width} * height * 4;

void checkResources() {
    MEMORYSTATUSEX memory{};
    memory.dwLength = sizeof(memory);
    // A graphics session maps 768 MiB for shared translations. Vulkan also
    // needs host-visible upload and readback buffers.
    if (GlobalMemoryStatusEx(&memory) &&
        (memory.ullAvailPageFile < (768ull << 20) + 2 * plane || memory.ullAvailPhys < 2 * plane))
        throw std::runtime_error("low_memory");

    // Download.cpp and the store check the selected volume separately.
    // The index and the boot's temporary mount tree may live on other disks.
    for (auto key : {L"LOCALAPPDATA", L"TEMP"}) {
        wchar_t path[32768];
        auto n = GetEnvironmentVariableW(key, path, ARRAYSIZE(path));
        ULARGE_INTEGER available{};
        if (n && n < ARRAYSIZE(path) &&
            GetDiskFreeSpaceExW(path, &available, nullptr, nullptr) && !available.QuadPart)
            throw std::runtime_error("no_space");
    }
}

void checkComponents(bool download) {
    std::wstring exe(32768, L'\0');
    auto count = GetModuleFileNameW(nullptr, exe.data(), static_cast<DWORD>(exe.size()));
    if (!count || count >= exe.size()) throw std::runtime_error("components_missing");
    exe.resize(count);
    auto dir = fs::path(exe).parent_path();
    requireComponents(dir);
    for (auto file : {L"wsm.exe", L"Wsm.Guest.exe", L"wsm-launcher-store.exe"}) {
        DWORD type{};
        if (!GetBinaryTypeW((dir / file).c_str(), &type) || type != SCS_64BIT_BINARY)
            throw std::runtime_error("components_missing");
    }
    if (download) {
        DWORD type{};
        if (!GetBinaryTypeW((dir / L"wsm-fwprep.exe").c_str(), &type) || type != SCS_64BIT_BINARY)
            throw std::runtime_error("components_missing");
    }
    std::unique_ptr<std::remove_pointer_t<HMODULE>, decltype(&FreeLibrary)> host(
        LoadLibraryExW((dir / L"wsm_host.dll").c_str(), nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32),
        FreeLibrary);
    if (!host) throw std::runtime_error("components_missing");
    for (auto symbol : {"wsm_host_create", "wsm_host_run", "wsm_host_input",
                        "wsm_host_stop", "wsm_host_preview", "wsm_host_setup", "wsm_host_destroy"}) {
        if (!GetProcAddress(host.get(), symbol)) throw std::runtime_error("components_missing");
    }
}

void composition() {
    auto check = [](HRESULT hr) {
        if (hr == E_OUTOFMEMORY) throw std::runtime_error("low_memory");
        if (FAILED(hr)) throw std::runtime_error("d3d_unavailable");
    };
    ComPtr<IDXGIFactory4> factory;
    ComPtr<ID3D12Device> device;
    ComPtr<ID3D12CommandQueue> queue;
    check(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory)));
    check(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, IID_PPV_ARGS(&device)));
    ComPtr<IDXGIAdapter3> adapter;
    DXGI_QUERY_VIDEO_MEMORY_INFO info{};
    if (SUCCEEDED(factory->EnumAdapterByLuid(device->GetAdapterLuid(), IID_PPV_ARGS(&adapter))) &&
        SUCCEEDED(adapter->QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &info)) &&
        info.Budget && (info.CurrentUsage >= info.Budget || info.Budget - info.CurrentUsage < 2 * plane))
        throw std::runtime_error("low_memory");

    D3D12_COMMAND_QUEUE_DESC spec{};
    check(device->CreateCommandQueue(&spec, IID_PPV_ARGS(&queue)));
    // Mirror wsm-display's composition chain. A D3D12 device alone doesn't
    // establish support for the flip model used by SwapChainPanel.
    DXGI_SWAP_CHAIN_DESC1 desc{};
    desc.Width = width;
    desc.Height = height;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    desc.BufferCount = 2;
    desc.Scaling = DXGI_SCALING_STRETCH;
    desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
    desc.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
    ComPtr<IDXGISwapChain1> chain;
    check(factory->CreateSwapChainForComposition(queue.Get(), &desc, nullptr, &chain));
}
} // namespace

void preflight(bool download) {
    checkComponents(download);
    checkResources();
    composition();
    // The probe exercises the installed reims bridge in a disposable process.
    auto reply = request(R"({"op":"probeGraphics"})");
    auto result = winrt::Windows::Data::Json::JsonObject::Parse(winrt::to_hstring(reply));
    if (!result.GetNamedBoolean(L"ok"))
        throw std::runtime_error(winrt::to_string(result.GetNamedString(L"error")));
}

} // namespace wsm
