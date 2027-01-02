#pragma once

#include <windows.h>
#define DIRECTINPUT_VERSION 0x0800
#include <dinput.h>
#include <winrt/base.h>
#include <bitset>

#pragma comment(lib, "dinput8.lib")
#pragma comment(lib, "dxguid.lib")

namespace wsm {

// DirectInput represents the E0 prefix in bit 7. The host expects the same
// scan code and extended bit that it receives from WM_KEYDOWN/WM_KEYUP.
constexpr LPARAM keyScan(DWORD key) {
    return ((key & 0x7f) << 16) | ((key & 0x80) << 17);
}

struct GuestKeys {
    std::bitset<256> held;

    enum class Action { Ignore, Forward, Menu, Fullscreen, ToggleInput };
    Action update(DWORD key, bool down) {
        if (key >= held.size() || held[key] == down) return Action::Ignore;
        held[key] = down;
        if (key == DIK_F11) return down ? Action::Fullscreen : Action::Ignore;
        if (key == DIK_F10) return down ? Action::Menu : Action::Ignore;
        if (down && (key == DIK_LCONTROL || key == DIK_RCONTROL || key == DIK_LMENU || key == DIK_RMENU) &&
            (held[DIK_LCONTROL] || held[DIK_RCONTROL]) && (held[DIK_LMENU] || held[DIK_RMENU]))
            return Action::ToggleInput;
        return Action::Forward;
    }
};

// One foreground top-level window owns the device only while its desktop
// has focus. The wait callback merely wakes the UI thread, which drains it.
class GuestKeyboard {
    winrt::com_ptr<IDirectInput8W> input;
    winrt::com_ptr<IDirectInputDevice8W> device;
    winrt::handle signal;
    HANDLE wait{};
    GuestKeys keys;

    static void CALLBACK notify(void* window, BOOLEAN) noexcept {
        PostMessageW(static_cast<HWND>(window), ready, 0, 0);
    }

public:
    static constexpr UINT ready = WM_APP + 43;
    ~GuestKeyboard() { release(); }
    bool active() const { return device != nullptr; }

    bool acquire(HWND window) {
        if (active()) return true;
        if (GetForegroundWindow() != window) return false;
        if (!input && FAILED(DirectInput8Create(GetModuleHandleW(nullptr), DIRECTINPUT_VERSION,
                                                 IID_IDirectInput8W, input.put_void(), nullptr))) return false;
        winrt::com_ptr<IDirectInputDevice8W> keyboard;
        DIPROPDWORD buffer{{sizeof(DIPROPDWORD), sizeof(DIPROPHEADER), 0, DIPH_DEVICE}, 128};
        if (!signal) signal.attach(CreateEventW(nullptr, FALSE, FALSE, nullptr));
        // Foreground exclusive mode disables the shell's Windows key handling.
        if (!signal || FAILED(input->CreateDevice(GUID_SysKeyboard, keyboard.put(), nullptr)) ||
            FAILED(keyboard->SetDataFormat(&c_dfDIKeyboard)) ||
            FAILED(keyboard->SetCooperativeLevel(window, DISCL_FOREGROUND | DISCL_EXCLUSIVE)) ||
            FAILED(keyboard->SetProperty(DIPROP_BUFFERSIZE, &buffer.diph)) ||
            FAILED(keyboard->SetEventNotification(signal.get())) || FAILED(keyboard->Acquire())) return false;
        device = std::move(keyboard);
        if (!RegisterWaitForSingleObject(&wait, signal.get(), notify, window, INFINITE, WT_EXECUTEDEFAULT)) {
            release();
            return false;
        }
        return true;
    }

    void release() noexcept {
        if (!device) return;
        device->Unacquire();
        if (wait) UnregisterWaitEx(wait, INVALID_HANDLE_VALUE);
        wait = nullptr;
        device->SetEventNotification(nullptr);
        device = nullptr;
        keys.held.reset();
    }

    bool drain(auto dispatch) {
        while (device) {
            DIDEVICEOBJECTDATA events[32];
            DWORD count = ARRAYSIZE(events);
            // Overflow may have lost a key-up. Release the entire chord.
            if (device->GetDeviceData(sizeof(events[0]), events, &count, 0) != DI_OK) return false;
            if (!count) break;
            for (DWORD i = 0; i < count && device; ++i) {
                auto key = events[i].dwOfs;
                bool down = (events[i].dwData & 0x80) != 0;
                dispatch(keys.update(key, down), keyScan(key), down);
            }
        }
        return true;
    }
};

} // namespace wsm
