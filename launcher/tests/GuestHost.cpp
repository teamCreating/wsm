// Isolated ABI fixture for GuestTests.cpp. Do not stage this DLL with WSM.
#include "../Host.h"
#include <d3d12.h>
#include <dxgi1_4.h>
#include <wrl/client.h>
#include <atomic>
#include <string>

#pragma comment(lib, "d3d12.lib")
#pragma comment(lib, "dxgi.lib")
#pragma comment(linker, "/export:wsm_host_create")
#pragma comment(linker, "/export:wsm_host_run")
#pragma comment(linker, "/export:wsm_host_stop")
#pragma comment(linker, "/export:wsm_host_input")
#pragma comment(linker, "/export:wsm_host_preview")
#pragma comment(linker, "/export:wsm_host_destroy")

using Microsoft::WRL::ComPtr;

struct WsmHost {
    WsmCallbacks callbacks;
    std::atomic_bool stopped{}, ready{};
};

WsmHost* wsm_host_create(WsmCallbacks const* callbacks) {
    if (!callbacks || callbacks->size != sizeof(WsmCallbacks) || callbacks->version != 1) return nullptr;
    return new WsmHost{*callbacks};
}

// Paint the actual swap chain once. Resizing a static desktop must show all
// four quadrants without another Present or a change to the guest resolution.
static bool paint(ID3D12Device* device, ID3D12CommandQueue* queue, IDXGISwapChain1* chain) {
    ComPtr<ID3D12Resource> back;
    ComPtr<ID3D12DescriptorHeap> heap;
    ComPtr<ID3D12CommandAllocator> allocator;
    ComPtr<ID3D12GraphicsCommandList> list;
    ComPtr<ID3D12Fence> fence;
    D3D12_DESCRIPTOR_HEAP_DESC desc{D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1};
    if (FAILED(chain->GetBuffer(0, IID_PPV_ARGS(&back))) ||
        FAILED(device->CreateDescriptorHeap(&desc, IID_PPV_ARGS(&heap))) ||
        FAILED(device->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence))) ||
        FAILED(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, IID_PPV_ARGS(&allocator))) ||
        FAILED(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, allocator.Get(), nullptr,
                                         IID_PPV_ARGS(&list)))) return false;
    auto rtv = heap->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(back.Get(), nullptr, rtv);
    D3D12_RESOURCE_BARRIER barrier{};
    barrier.Transition = {back.Get(), 0, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET};
    list->ResourceBarrier(1, &barrier);
    float colors[4][4]{{1,0,0,1}, {0,1,0,1}, {0,0,1,1}, {1,1,0,1}};
    for (int i = 0; i < 4; ++i) {
        int x = (i % 2) * 1280, y = (i / 2) * 720;
        D3D12_RECT area{x, y, x + 1280, y + 720};
        list->ClearRenderTargetView(rtv, colors[i], 1, &area);
    }
    // One-pixel checks downsample to mid-gray at exactly half size. Point
    // sampling either axis would leave at least one channel at 0 or 255.
    colors[3][2] = 1;
    for (int i = 0; i < 4; ++i) {
        D3D12_RECT checks[16 * 16];
        for (int j = 0; j < 16 * 16; ++j) {
            int x = 304 + (j % 16) * 2 + i % 2, y = 164 + (j / 16) * 2 + i / 2;
            checks[j] = {x, y, x + 1, y + 1};
        }
        list->ClearRenderTargetView(rtv, colors[i], ARRAYSIZE(checks), checks);
    }
    std::swap(barrier.Transition.StateBefore, barrier.Transition.StateAfter);
    list->ResourceBarrier(1, &barrier);
    if (FAILED(list->Close())) return false;
    ID3D12CommandList* commands[]{list.Get()};
    queue->ExecuteCommandLists(1, commands);
    return SUCCEEDED(queue->Signal(fence.Get(), 1)) && SUCCEEDED(fence->SetEventOnCompletion(1, nullptr));
}

int wsm_host_run(WsmHost* host) {
    wchar_t id[33]{}, mode[64]{};
    if (!GetEnvironmentVariableW(L"WSM_INSTANCE_ID", id, 33) ||
        !GetEnvironmentVariableW(L"WSM_DISPLAY_MODE", mode, 64) ||
        wcscmp(mode, L"1280x720@2")) return 21;
    HANDLE done = OpenEventW(SYNCHRONIZE, FALSE, (std::wstring(L"Local\\GuestFixture.") + id).c_str());
    if (!done) return 22;
    ComPtr<IDXGIFactory4> factory;
    ComPtr<ID3D12Device> device;
    ComPtr<ID3D12CommandQueue> queue;
    D3D12_COMMAND_QUEUE_DESC commands{};
    if (FAILED(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory))) ||
        FAILED(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, IID_PPV_ARGS(&device))) ||
        FAILED(device->CreateCommandQueue(&commands, IID_PPV_ARGS(&queue)))) return 23;
    DXGI_SWAP_CHAIN_DESC1 desc{};
    desc.Width = 2560;
    desc.Height = 1440;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    desc.BufferCount = 2;
    desc.Scaling = DXGI_SCALING_STRETCH;
    desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
    desc.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
    auto cb = host->callbacks;
    for (int pass = 0; pass < 2; ++pass) {
        ComPtr<IDXGISwapChain1> chain;
        if (FAILED(factory->CreateSwapChainForComposition(queue.Get(), &desc, nullptr, &chain))) return 24;
        if (!cb.bind(cb.context, chain.Get(), desc.Width, desc.Height)) return 25;
        if (pass && !paint(device.Get(), queue.Get(), chain.Get())) return 29;
        if (FAILED(chain->Present(1, 0))) return 26;
        cb.cursor(cb.context, pass ? LoadCursorW(nullptr, IDC_ARROW) : nullptr);
        if (pass == 0) {
            if (!cb.bind(cb.context, nullptr, 0, 0)) return 27;
        } else {
            host->ready = true;
            auto deadline = GetTickCount64() + 90000;
            while (!host->stopped && WaitForSingleObject(done, 25) == WAIT_TIMEOUT) {
                if (GetTickCount64() > deadline) return 28;
            }
        }
    }
    CloseHandle(done);
    if (host->stopped) return 2;
    return GetEnvironmentVariableW(L"WSM_FIXTURE_FAILURE", nullptr, 0) ? 4 : 0;
}

void wsm_host_stop(WsmHost* host) { host->stopped = true; }
void wsm_host_input(WsmHost*, UINT, WPARAM, LPARAM, int, int) {}

uint64_t wsm_host_preview(WsmHost* host, uint8_t* dst, uint32_t w, uint32_t h, uint64_t previous) {
    if (!host->ready || previous) return 0;
    for (uint32_t y = 0; y < h; ++y) {
        for (uint32_t x = 0; x < w; ++x) {
            *dst++ = uint8_t(x);
            *dst++ = uint8_t(y);
            *dst++ = 75;
            *dst++ = 255;
        }
    }
    return 1;
}

void wsm_host_destroy(WsmHost* host) { delete host; }
