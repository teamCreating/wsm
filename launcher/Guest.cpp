#include "pch.h"
#include "App.xaml.h"
#include "Ui.h"
#include "Host.h"
#include "SessionLog.h"

#include <winrt/Microsoft.UI.Input.h>
#include <winrt/Microsoft.UI.Xaml.Automation.h>
#include <winrt/Microsoft.UI.Xaml.Input.h>
#include <winrt/Microsoft.UI.Xaml.Media.h>
#include <winrt/Windows.System.h>
#include <winrt/Windows.UI.h>
#include <winrt/Windows.UI.Core.h>
#include <microsoft.ui.xaml.media.dxinterop.h>
#include <inspectable.h>
#include <commdlg.h>
#include <shellscalingapi.h>
#include <algorithm>
#include <cmath>
#include <filesystem>
#include <fstream>
#include <future>
#include <map>
#include <vector>

namespace ABI::Microsoft::UI::Input { struct IInputCursor; }
#include <Microsoft.UI.Input.InputCursor.Interop.h>

#pragma comment(lib, "comdlg32.lib")
#pragma comment(lib, "gdi32.lib")
#pragma comment(lib, "shcore.lib")

namespace {
using namespace ui;
using namespace std::chrono_literals;
namespace mi = winrt::Microsoft::UI::Input;
namespace mw = winrt::Microsoft::UI::Windowing;
namespace fs = std::filesystem;
using Key = winrt::Windows::System::VirtualKey;
using Cursor = std::shared_ptr<std::remove_pointer_t<HCURSOR>>;
int guestResult = 3;

std::wstring setting(wchar_t const* key) {
    std::wstring value(32768, 0);
    auto n = GetEnvironmentVariableW(key, value.data(), static_cast<DWORD>(value.size()));
    if (!n || n >= value.size()) throw hresult_invalid_argument();
    value.resize(n);
    return value;
}

bool ready(auto const& task) { return task.valid() && task.wait_for(0ms) == std::future_status::ready; }

struct Preview {
    std::vector<uint8_t> pixels;
    uint64_t serial{};
};

struct Monitor {
    hstring device;
    HMONITOR handle{};

    static BOOL CALLBACK match(HMONITOR monitor, HDC, LPRECT, LPARAM context) {
        auto& target = *reinterpret_cast<Monitor*>(context);
        MONITORINFOEXW info{sizeof(info)};
        if (GetMonitorInfoW(monitor, &info) && target.device == info.szDevice) {
            target.handle = monitor;
            return FALSE;
        }
        return TRUE;
    }
};

// This file is only a placement hint. Losing it must never prevent boot or
// change the requested mode in instance.json.
struct Placement {
    fs::path file = fs::path(setting(L"WSM_DATA_DIR")).parent_path() / L"window.json";
    JsonObject data;
    std::string saved;
    uint64_t next{};
    std::future<bool> writing;

    bool restore(Window const& window, HWND handle) {
        try {
            auto n = fs::file_size(file);
            if (n <= 16384) {
                std::string json(static_cast<size_t>(n), 0);
                if (std::ifstream(file, std::ios::binary).read(json.data(), n))
                    data = JsonObject::Parse(to_hstring(json));
            }
        } catch (...) {}
        Monitor target{data.GetNamedString(L"monitor", L"")};
        EnumDisplayMonitors(nullptr, nullptr, Monitor::match, reinterpret_cast<LPARAM>(&target));
        if (!target.handle) target.handle = MonitorFromWindow(handle, MONITOR_DEFAULTTONEAREST);
        MONITORINFO info{sizeof(info)};
        GetMonitorInfoW(target.handle, &info);
        auto r = info.rcWork;
        int width = r.right - r.left, height = r.bottom - r.top;
        UINT dpi = GetDpiForWindow(handle), unused{};
        GetDpiForMonitor(target.handle, MDT_EFFECTIVE_DPI, &dpi, &unused);
        auto scale = dpi / 96.0;
        auto dip = [&](hstring const& key, double fallback) {
            double value = data.GetNamedNumber(key, fallback);
            return int(std::round(std::clamp(value, 0.0, 65536.0) * scale));
        };
        auto w = std::min(width, std::max(480, dip(L"widthDip", 1440)));
        auto h = std::min(height, std::max(320, dip(L"heightDip", 960)));
        auto x = std::min(width - w, dip(L"leftDip", (width - w) / (2 * scale)));
        auto y = std::min(height - h, dip(L"topDip", (height - h) / (2 * scale)));
        window.AppWindow().MoveAndResize({r.left + x, r.top + y, w, h});
        window.Activate();
        if (data.GetNamedBoolean(L"maximized", false)) ShowWindow(handle, SW_MAXIMIZE);
        return data.GetNamedBoolean(L"fullscreen", false);
    }

    void save(HWND handle, bool full, unsigned width, unsigned height, int factor, bool final) noexcept try {
        if (!final && GetTickCount64() < next) return;
        next = GetTickCount64() + 1000;
        if (writing.valid()) {
            if (!final && !ready(writing)) return;
            if (!writing.get()) saved.clear();
        }
        auto putNumber = [&](hstring const& key, double value) {
            data.SetNamedValue(key, JsonValue::CreateNumberValue(value));
        };
        if (!full && !IsIconic(handle)) {
            bool maximized = IsZoomed(handle) != 0;
            data.SetNamedValue(L"maximized", JsonValue::CreateBooleanValue(maximized));
            MONITORINFOEXW info{sizeof(info)};
            RECT r{};
            if (GetMonitorInfoW(MonitorFromWindow(handle, MONITOR_DEFAULTTONEAREST), &info)) {
                put(data, L"monitor", info.szDevice);
                if (!maximized && GetWindowRect(handle, &r)) {
                    auto dip = 96.0 / GetDpiForWindow(handle);
                    putNumber(L"leftDip", (r.left - info.rcWork.left) * dip);
                    putNumber(L"topDip", (r.top - info.rcWork.top) * dip);
                    putNumber(L"widthDip", (r.right - r.left) * dip);
                    putNumber(L"heightDip", (r.bottom - r.top) * dip);
                }
            }
        }
        data.SetNamedValue(L"fullscreen", JsonValue::CreateBooleanValue(full));
        putNumber(L"pixelWidth", width);
        putNumber(L"pixelHeight", height);
        putNumber(L"scale", factor);
        auto current = to_string(data.Stringify());
        if (current == saved) return;
        saved = std::move(current);
        if (final) saveFile(file, saved);
        else writing = std::async(std::launch::async, saveFile, file, saved);
    } catch (...) {}
};

// All UI state and channel access stay on this window's dispatcher. Only
// run(), preview() and the renderer callbacks cross the Rust boundary off it.
struct GuestWindow {
    wsm::GuestChannel channel;
    Placement placement;
    mw::AppWindowPresenter previous{nullptr};
    hstring id{setting(L"WSM_INSTANCE_ID")};
    Window window;
    TitleBar caption{nullptr};
    HWND handle = hwnd(window);
    FrameworkElement root = view(L"Desktop");
    MenuBar menu = find<MenuBar>(root, L"Menu");
    Grid viewport = find<Grid>(root, L"Viewport");
    SwapChainPanel panel = find<SwapChainPanel>(root, L"Panel");
    StackPanel progress;
    ProgressRing spinner;
    ScrollViewer scroller;
    winrt::Microsoft::UI::Dispatching::DispatcherQueue queue = window.DispatcherQueue();
    winrt::Microsoft::UI::Dispatching::DispatcherQueueTimer timer = queue.CreateTimer();
    std::map<hstring, ToggleMenuFlyoutItem> toggles;
    WsmHost* host{};
    std::future<int> run;
    std::future<Preview> preview;
    std::future<std::string> request;
    JsonObject prefs{nullptr};
    uint64_t lastFrame{}, started = GetTickCount64(), nextSetup{};
    wsm::SessionProgress state;
    SessionLog log;
    std::future<bool> logging;
    bool rotated{}, changed{};
    unsigned frameWidth{}, frameHeight{};
    int guestScale{1};
    bool discardPreview{}, reload{}, pixels{}, fullscreen{}, dialogOpen{}, stopping{}, finished{};
    Cursor sourceCursor, scaledCursor;
    bool cursorReady{};
    double cursorScale{};

    void title(hstring const& value) {
        caption.Title(value);
        window.Title(value);
        window.AppWindow().Title(value);
    }

    void open() {
        channel.attach(handle);
        caption = windowFrame(window,root,hstring{setting(L"WSM_DESKTOP_TITLE")});
        FILETIME time{};
        GetSystemTimeAsFileTime(&time);
        log.boot = (uint64_t(time.dwHighDateTime) << 32 | time.dwLowDateTime) / 10000;
        buildMenu();
        progress.Orientation(Orientation::Horizontal);
        progress.Spacing(8);
        progress.HorizontalAlignment(HorizontalAlignment::Center);
        progress.VerticalAlignment(VerticalAlignment::Center);
        progress.RequestedTheme(ElementTheme::Dark);
        progress.IsHitTestVisible(false);
        spinner.Width(16);
        spinner.Height(16);
        spinner.IsActive(true);
        TextBlock status;
        status.Text(tr(L"Booting"));
        progress.Children().Append(spinner);
        progress.Children().Append(status);
        viewport.Children().Clear();
        // SwapChainPanel rejects Background. Bubble pointer events from a
        // transparent child covering exactly the composited image.
        Border hitArea;
        hitArea.Background(Media::SolidColorBrush(winrt::Windows::UI::Color{}));
        panel.Children().Append(hitArea);
        panel.HorizontalAlignment(HorizontalAlignment::Center);
        panel.VerticalAlignment(VerticalAlignment::Center);
        panel.IsTabStop(true);
        panel.UseSystemFocusVisuals(false);
        Automation::AutomationProperties::SetName(panel, tr(L"GuestPanel"));
        scroller.Content(panel);
        scroller.IsTabStop(false);
        scroller.ZoomMode(ZoomMode::Disabled);
        viewport.Children().Append(scroller);
        viewport.Children().Append(progress);
        inputEvents();
        viewport.SizeChanged([this](auto&&, auto&&) { layout(); });
        panel.CompositionScaleChanged([this](auto&&, auto&&) { layout(); });
        window.AppWindow().Closing([this](auto&&, auto const& e) {
            if (!finished) {
                e.Cancel(true);
                if (!stopping) confirmClose();
            }
        });
        bool restoreFull = false;
        try { restoreFull = placement.restore(window, handle); }
        catch (...) {
            placement.data = JsonObject{};
            window.Activate();
        }
        if (restoreFull) toggleFull();
        requestSettings(op(L"list"));
        timer.Interval(66ms);
        timer.Tick([this](auto&&, auto&&) {
            try { tick(); }
            catch (...) {
                if (!host || !run.valid()) return finish(3);
                // An optional preview or settings failure cannot terminate a live desktop.
                if (!dialogOpen) message(error(L"store_unavailable"));
            }
        });
        timer.Start();
    }

    void requestSettings(JsonObject const& command) {
        auto json = to_string(command.Stringify());
        request = std::async(std::launch::async, [json] { return wsm::request(json); });
    }

    void change(hstring const& key, hstring const& value) {
        updateChecks();
        if (!prefs || request.valid() || prefs.GetNamedString(key) == value) return;
        auto command = op(L"rename");
        put(command, L"id", id);
        put(command, key, value);
        command.SetNamedValue(L"base", prefs);
        command.SetNamedValue(L"revision", prefs.GetNamedValue(L"revision"));
        requestSettings(command);
    }

    void refresh() {
        JsonObject data{nullptr};
        try { data = JsonObject::Parse(to_hstring(request.get())); }
        catch (...) {
            if (!prefs) return finish(3);
            message(error(L"store_unavailable"));
            return;
        }
        if (!data.GetNamedBoolean(L"ok")) {
            if (!prefs) return finish(3);
            message(error(data.GetNamedString(L"error")));
            return;
        }
        for (auto const& entry : data.GetNamedArray(L"instances")) {
            auto item = entry.GetObject();
            if (item.GetNamedString(L"id") != id) continue;
            bool changed = prefs &&
                (prefs.GetNamedString(L"displayPolicy") != item.GetNamedString(L"displayPolicy") ||
                 prefs.GetNamedString(L"guestScale") != item.GetNamedString(L"guestScale") ||
                 prefs.GetNamedNumber(L"width") != item.GetNamedNumber(L"width") ||
                 prefs.GetNamedNumber(L"height") != item.GetNamedNumber(L"height"));
            prefs = item;
            state.revision = uint64_t(prefs.GetNamedNumber(L"revision"));
            title(item.GetNamedString(L"name"));
            pixels = item.GetNamedString(L"view") == L"pixels";
            auto mode = pixels ? ScrollMode::Enabled : ScrollMode::Disabled;
            auto bars = pixels ? ScrollBarVisibility::Auto : ScrollBarVisibility::Disabled;
            scroller.HorizontalScrollMode(mode);
            scroller.VerticalScrollMode(mode);
            scroller.HorizontalScrollBarVisibility(bars);
            scroller.VerticalScrollBarVisibility(bars);
            updateChecks();
            layout();
            if (changed && host) message(tr(L"GuestRestartNeeded"));
            return;
        }
        if (!host) return finish(3);
    }

    void start() {
        bool follow = prefs.GetNamedString(L"displayPolicy") == L"follow";
        auto scale = prefs.GetNamedString(L"guestScale");
        int w = int(std::round(follow ? viewport.ActualWidth() : prefs.GetNamedNumber(L"width")));
        int h = int(std::round(follow ? viewport.ActualHeight() : prefs.GetNamedNumber(L"height")));
        bool automatic = scale == L"auto" && panel.CompositionScaleX() >= 1.5 && w <= 1920 && h <= 1080;
        int factor = (scale == L"2" || automatic) ? 2 : 1;
        guestScale = factor;
        w = std::clamp(w, 1024, 3840 / factor);
        h = std::clamp(h, 640, 2160 / factor);
        auto mode = std::to_wstring(w) + L"x" + std::to_wstring(h) + L"@" + std::to_wstring(factor);
        if (!SetEnvironmentVariableW(L"WSM_DISPLAY_MODE", mode.c_str())) return finish(3);
        WsmCallbacks callbacks;
        callbacks.context = this;
        callbacks.bind = bind;
        callbacks.cursor = cursor;
        host = wsm_host_create(&callbacks);
        if (!host) return finish(3);
        run = std::async(std::launch::async, [h = host] { return wsm_host_run(h); });
    }

    void record(bool final) noexcept try {
        if (logging.valid()) {
            if (!final && !ready(logging)) return;
            rotated |= logging.get();
        }
        if (!changed && !final) return;
        log.elapsed = GetTickCount64() - started;
        auto instance = placement.file.parent_path();
        if (final) log.write(instance,!rotated);
        else logging = std::async(std::launch::async, &SessionLog::write, log, instance, !rotated);
        changed = false;
    } catch (...) {}

    void tick() {
        if (ready(run)) {
            if (preview.valid()) {
                if (!ready(preview)) return;
                preview = {};
            }
            return finish(run.get());
        }
        if (ready(preview)) {
            try {
                auto frame = preview.get();
                if (frame.serial && !discardPreview && !stopping && channel.publish(frame.pixels))
                    lastFrame = frame.serial;
            } catch (...) { lastFrame = 0; }
        }
        channel.progress(state);
        auto cmd = channel.poll();
        if (cmd.activate) {
            if (!IsWindowVisible(handle)) window.AppWindow().Show();
            activate(window);
        }
        if (cmd.refresh) {
            if (!cmd.name.empty()) title(hstring{cmd.name});
            reload = true;
        }
        if (stopping) return;
        if (state.presented) placement.save(handle, fullscreen, frameWidth, frameHeight, guestScale, false);
        if (ready(request)) refresh();
        if (finished) return;
        if (reload && !request.valid()) {
            reload = false;
            requestSettings(op(L"list"));
        }
        if (!host && prefs && viewport.ActualWidth() > 0 && viewport.ActualHeight() > 0) start();
        if (host && GetTickCount64() >= nextSetup) {
            nextSetup = GetTickCount64() + 500;
            state.setup = wsm_host_setup(host);
            if (log.setup != state.setup) {
                log.setup = state.setup;
                changed = true;
            }
        }
        if (host && frameWidth && !state.presented) {
            // A bound chain does not yet prove that Present succeeded.
            uint8_t sample[4]{};
            if (wsm_host_preview(host, sample, 1, 1, 0)) {
                state.presented = true;
                if (!log.firstFrame) log.firstFrame = GetTickCount64() - started;
                log.width = frameWidth;
                log.height = frameHeight;
                log.scale = guestScale;
                changed = true;
                spinner.IsActive(false);
                progress.Visibility(Visibility::Collapsed);
            }
        }
        if (changed || logging.valid()) record(false);
        if (cmd.preview && host && state.presented) {
            if (preview.valid()) {
                if (cmd.forceFrame) discardPreview = true;
                return;
            }
            discardPreview = false;
            try { preview = std::async(std::launch::async, [h = host, previous = cmd.forceFrame ? 0 : lastFrame] {
                Preview p;
                p.pixels.resize(wsm::previewBytes);
                p.serial = wsm_host_preview(h, p.pixels.data(), wsm::previewWidth, wsm::previewHeight, previous);
                return p;
            }); } catch (...) { lastFrame = 0; }
        }
    }

    void finish(int code) {
        if (finished) return;
        guestResult = code;
        finished = true;
        timer.Stop();
        if (state.presented) placement.save(handle, fullscreen, frameWidth, frameHeight, guestScale, true);
        if (host && code != 4) {
            log.setup = wsm_host_setup(host);
            log.exitCode = code;
            record(true);
        }
        if (host) {
            panel.as<::ISwapChainPanelNative>()->SetSwapChain(nullptr);
            wsm_host_destroy(host);
            host = nullptr;
        }
        window.Close();
    }

    static bool bind(void* context, IUnknown* chain, unsigned w, unsigned h) noexcept try {
        auto self = static_cast<GuestWindow*>(context);
        com_ptr<IDXGISwapChain> swap;
        if (chain) check_hresult(chain->QueryInterface(IID_PPV_ARGS(swap.put())));
        auto reply = std::make_shared<std::promise<bool>>();
        auto result = reply->get_future();
        if (!self->queue.TryEnqueue([self, swap, reply, w, h] {
            try {
                if (self->stopping || self->finished) { reply->set_value(false); return; }
                check_hresult(self->panel.as<::ISwapChainPanelNative>()->SetSwapChain(swap.get()));
                if (self->state.presented) self->release();
                self->state.presented = false;
                self->discardPreview = true;
                if (!swap) {
                    self->frameWidth = self->frameHeight = 0;
                    reply->set_value(true);
                    return;
                }
                self->frameWidth = w;
                self->frameHeight = h;
                self->layout();
                if (!self->dialogOpen) self->panel.Focus(FocusState::Programmatic);
                reply->set_value(true);
            } catch (...) { reply->set_value(false); }
        })) return false;
        return result.wait_for(10s) == std::future_status::ready && result.get();
    } catch (...) { return false; }

    static void cursor(void* context, HCURSOR image) noexcept try {
        auto self = static_cast<GuestWindow*>(context);
        Cursor copy(image ? CopyCursor(image) : nullptr, DestroyCursor);
        if (image && !copy) return;
        self->queue.TryEnqueue([self, copy] {
            if (self->finished) return;
            self->sourceCursor = copy;
            self->cursorReady = true;
            self->cursorScale = 0;
            self->layout();
        });
    } catch (...) {}

    void updateCursor(double factor) noexcept try {
        if (!cursorReady || factor == cursorScale) return;
        HCURSOR image{};
        if (sourceCursor) {
            ICONINFO icon{};
            if (!GetIconInfo(sourceCursor.get(), &icon)) return;
            BITMAP bitmap{};
            GetObjectW(icon.hbmColor ? icon.hbmColor : icon.hbmMask, sizeof(bitmap), &bitmap);
            if (icon.hbmColor) DeleteObject(icon.hbmColor);
            else bitmap.bmHeight /= 2;
            DeleteObject(icon.hbmMask);
            image = static_cast<HCURSOR>(CopyImage(sourceCursor.get(), IMAGE_CURSOR,
                std::max(1, int(std::round(bitmap.bmWidth * factor))),
                std::max(1, int(std::round(bitmap.bmHeight * factor))), 0));
        } else {
            uint8_t mask[128], bits[128]{};
            memset(mask, 0xff, sizeof(mask));
            image = CreateCursor(nullptr, 0, 0, 32, 32, mask, bits);
        }
        if (!image) return;
        Cursor owned(image, DestroyCursor);
        namespace abi = ::ABI::Microsoft::UI::Input;
        auto factory = get_activation_factory<mi::InputCursor, abi::IInputCursorStaticsInterop>();
        mi::InputCursor input{nullptr};
        check_hresult(factory->CreateFromHCursor(image, reinterpret_cast<abi::IInputCursor**>(put_abi(input))));
        panel.as<IUIElementProtected>().ProtectedCursor(input);
        scaledCursor = std::move(owned);
        cursorScale = factor;
    } catch (...) {}

    void layout() {
        if (!frameWidth || !frameHeight || viewport.ActualWidth() <= 0 || viewport.ActualHeight() <= 0) return;
        double sx = panel.CompositionScaleX(), sy = panel.CompositionScaleY();
        if (sx <= 0 || sy <= 0) return;
        double fit = pixels ? 1.0 : std::min(viewport.ActualWidth() * sx / frameWidth,
                                             viewport.ActualHeight() * sy / frameHeight);
        panel.Width(std::round(frameWidth * fit) / sx);
        panel.Height(std::round(frameHeight * fit) / sy);
        updateCursor(fit);
    }

    void send(UINT message, WPARAM w = 0, LPARAM l = 0) {
        if (!host || stopping || !state.presented) return;
        int width = int(std::round(panel.ActualWidth() * panel.CompositionScaleX()));
        int height = int(std::round(panel.ActualHeight() * panel.CompositionScaleY()));
        wsm_host_input(host, message, w, l, width, height);
    }

    void release() {
        send(WM_KILLFOCUS);
        panel.ReleasePointerCaptures();
    }

    void focusMenu() {
        release();
        menu.Visibility(Visibility::Visible);
        menu.Items().GetAt(0).Focus(FocusState::Keyboard);
    }

    void focusGuest() {
        if (fullscreen) menu.Visibility(Visibility::Collapsed);
        panel.Focus(FocusState::Programmatic);
    }

    void key(Input::KeyRoutedEventArgs const& e, bool down) {
        if (dialogOpen) return;
        auto value = e.Key();
        auto status = e.KeyStatus();
        if (value == Key::F11 || value == Key::F10) {
            if (down && !status.WasKeyDown) {
                if (value == Key::F11) toggleFull();
                else focusMenu();
            }
            e.Handled(true);
            return;
        }
        if (panel.FocusState() == FocusState::Unfocused || !state.presented) return;
        if (down && (value == Key::Control || value == Key::Menu) &&
            (GetKeyState(VK_CONTROL) & 0x8000) && (GetKeyState(VK_MENU) & 0x8000)) {
            focusMenu();
            e.Handled(true);
            return;
        }
        if (value == Key::LeftWindows || value == Key::RightWindows ||
            (GetKeyState(VK_LWIN) & 0x8000) || (GetKeyState(VK_RWIN) & 0x8000) ||
            (status.IsMenuKeyDown && (value == Key::F4 || value == Key::Tab || value == Key::Space))) {
            release();
            return;
        }
        auto scan = (status.ScanCode << 16) | (status.IsExtendedKey ? 1u << 24 : 0u);
        send(down ? WM_KEYDOWN : WM_KEYUP, 0, scan);
        e.Handled(true);
    }

    void pointer(Input::PointerRoutedEventArgs const& e, bool wheel = false) {
        if (!host || !state.presented || dialogOpen) return;
        auto point = e.GetCurrentPoint(panel);
        auto position = point.Position();
        if (position.X < 0 || position.X >= panel.ActualWidth() ||
            position.Y < 0 || position.Y >= panel.ActualHeight()) {
            send(WM_MOUSELEAVE);
            panel.ReleasePointerCapture(e.Pointer());
            return;
        }
        auto p = point.Properties();
        if (wheel) {
            send(p.IsHorizontalMouseWheel() ? WM_MOUSEHWHEEL : WM_MOUSEWHEEL,
                 MAKEWPARAM(0, p.MouseWheelDelta()));
            e.Handled(true);
            return;
        }
        WORD mask = (p.IsLeftButtonPressed() ? MK_LBUTTON : 0) |
                    (p.IsRightButtonPressed() ? MK_RBUTTON : 0) |
                    (p.IsMiddleButtonPressed() ? MK_MBUTTON : 0) |
                    (p.IsXButton1Pressed() ? MK_XBUTTON1 : 0) |
                    (p.IsXButton2Pressed() ? MK_XBUTTON2 : 0);
        WORD extra{};
        UINT message = WM_MOUSEMOVE;
        using Kind = mi::PointerUpdateKind;
        switch (p.PointerUpdateKind()) {
        case Kind::LeftButtonPressed: message = WM_LBUTTONDOWN; break;
        case Kind::LeftButtonReleased: message = WM_LBUTTONUP; break;
        case Kind::RightButtonPressed: message = WM_RBUTTONDOWN; break;
        case Kind::RightButtonReleased: message = WM_RBUTTONUP; break;
        case Kind::MiddleButtonPressed: message = WM_MBUTTONDOWN; break;
        case Kind::MiddleButtonReleased: message = WM_MBUTTONUP; break;
        case Kind::XButton1Pressed: message = WM_XBUTTONDOWN; extra = XBUTTON1; break;
        case Kind::XButton1Released: message = WM_XBUTTONUP; extra = XBUTTON1; break;
        case Kind::XButton2Pressed: message = WM_XBUTTONDOWN; extra = XBUTTON2; break;
        case Kind::XButton2Released: message = WM_XBUTTONUP; extra = XBUTTON2; break;
        default: break;
        }
        if (message == WM_LBUTTONDOWN || message == WM_RBUTTONDOWN ||
            message == WM_MBUTTONDOWN || message == WM_XBUTTONDOWN) {
            focusGuest();
            panel.CapturePointer(e.Pointer());
        }
        auto x = int(position.X * panel.CompositionScaleX());
        auto y = int(position.Y * panel.CompositionScaleY());
        send(message, MAKEWPARAM(mask, extra), MAKELPARAM(x, y));
        if (!mask && message != WM_MOUSEMOVE) panel.ReleasePointerCapture(e.Pointer());
        e.Handled(true);
    }

    void inputEvents() {
        root.PreviewKeyDown([this](auto&&, auto const& e) { key(e, true); });
        root.PreviewKeyUp([this](auto&&, auto const& e) { key(e, false); });
        panel.PointerMoved([this](auto&&, auto const& e) { pointer(e); });
        panel.PointerPressed([this](auto&&, auto const& e) { pointer(e); });
        panel.PointerReleased([this](auto&&, auto const& e) { pointer(e); });
        panel.PointerWheelChanged([this](auto&&, auto const& e) { pointer(e, true); });
        panel.PointerExited([this](auto&&, auto&&) { send(WM_MOUSELEAVE); });
        panel.PointerCanceled([this](auto&&, auto&&) { send(WM_CANCELMODE); });
        panel.PointerCaptureLost([this](auto&&, auto&&) { send(WM_CAPTURECHANGED); });
        panel.LostFocus([this](auto&&, auto&&) { release(); });
        menu.GotFocus([this](auto&&, auto&&) { release(); });
        window.Activated([this](auto&&, auto const& e) {
            if (e.WindowActivationState() == WindowActivationState::Deactivated) release();
        });
    }

    void toggleFull() {
        fullscreen = !fullscreen;
        if (fullscreen) {
            previous = window.AppWindow().Presenter();
            window.AppWindow().SetPresenter(mw::AppWindowPresenterKind::FullScreen);
        } else {
            window.AppWindow().SetPresenter(previous);
            previous = nullptr;
        }
        caption.Visibility(fullscreen ? Visibility::Collapsed : Visibility::Visible);
        menu.Visibility(fullscreen ? Visibility::Collapsed : Visibility::Visible);
        updateChecks();
        focusGuest();
    }

    void updateChecks() {
        toggles.at(L"GuestFull").IsChecked(fullscreen);
        if (!prefs) return;
        auto follow = prefs.GetNamedString(L"displayPolicy") == L"follow";
        auto scale = prefs.GetNamedString(L"guestScale");
        toggles.at(L"FollowLabel").IsChecked(follow);
        toggles.at(L"GuestManual").IsChecked(!follow);
        toggles.at(L"ScaleAuto").IsChecked(scale == L"auto");
        toggles.at(L"ScaleOne").IsChecked(scale == L"1");
        toggles.at(L"ScaleTwo").IsChecked(scale == L"2");
        toggles.at(L"FitLabel").IsChecked(!pixels);
        toggles.at(L"PixelsLabel").IsChecked(pixels);
    }

    void launch(bool edit) {
        release();
        if (!wsm::openLauncher(edit)) message(tr(L"GuestLaunchFailed"));
    }

    void buildMenu() {
        auto group = [this](hstring const& key) {
            MenuBarItem item;
            item.Title(tr(key));
            menu.Items().Append(item);
            return item;
        };
        auto action = [](auto const& parent, hstring const& label, auto invoke) {
            MenuFlyoutItem item;
            item.Text(tr(label));
            item.Click([invoke](auto&&, auto&&) { invoke(); });
            parent.Items().Append(item);
            return item;
        };
        auto toggle = [this](auto const& parent, hstring const& label, auto invoke) {
            ToggleMenuFlyoutItem item;
            item.Text(tr(label));
            item.Click([invoke](auto&&, auto&&) { invoke(); });
            parent.Items().Append(item);
            toggles.emplace(label, item);
            return item;
        };
        auto instance = group(L"GuestInstance");
        action(instance, L"GuestReturn", [this] { launch(false); });
        action(instance, L"GuestDetails", [this] { launch(true); });
        instance.Items().Append(MenuFlyoutSeparator());
        for (auto key : {L"Restart", L"GuestShutdown"}) {
            MenuFlyoutItem item;
            item.Text(tr(key));
            item.IsEnabled(false);
            ToolTipService::SetToolTip(item, box_value(tr(L"GuestPowerUnavailable")));
            instance.Items().Append(item);
        }
        instance.Items().Append(MenuFlyoutSeparator());
        action(instance, L"GuestForce", [this] { confirmStop(); });

        auto display = group(L"GuestDisplay");
        toggle(display, L"FollowLabel", [this] { change(L"displayPolicy", L"follow"); });
        toggle(display, L"GuestManual", [this] { change(L"displayPolicy", L"manual"); });
        action(display, L"GuestResolution", [this] { launch(true); });
        MenuFlyoutSubItem scale;
        scale.Text(tr(L"GuestScale"));
        display.Items().Append(scale);
        toggle(scale, L"ScaleAuto", [this] { change(L"guestScale", L"auto"); });
        toggle(scale, L"ScaleOne", [this] { change(L"guestScale", L"1"); });
        toggle(scale, L"ScaleTwo", [this] { change(L"guestScale", L"2"); });
        display.Items().Append(MenuFlyoutSeparator());
        toggle(display, L"FitLabel", [this] { change(L"view", L"fit"); });
        toggle(display, L"PixelsLabel", [this] { change(L"view", L"pixels"); });
        toggle(display, L"GuestFull", [this] { toggleFull(); }).KeyboardAcceleratorTextOverride(tr(L"GuestF11"));

        auto input = group(L"GuestInput");
        action(input, L"GuestFocus", [this] { focusGuest(); });
        action(input, L"GuestRelease", [this] { focusMenu(); });
        action(input, L"GuestMapping", [this] { message(tr(L"GuestMappingText")); });
        auto help = group(L"GuestHelp");
        action(help, L"GuestInstructions", [this] { message(tr(L"GuestInstructionsText")); });
        action(help, L"GuestSummary", [this] { message(summary()); });
        action(help, L"GuestExport", [this] { exportSummary(); });
        action(help, L"GuestAbout", [this] { message(tr(L"GuestAboutText")); });
    }

    hstring summary() {
        return ui::format(L"GuestSummaryText", {to_hstring((GetTickCount64() - started) / 1000),
            to_hstring(frameWidth), to_hstring(frameHeight), to_hstring(MulDiv(GetDpiForWindow(handle), 100, 96)),
            prefs ? prefs.GetNamedString(L"build") : hstring{}});
    }

    ContentDialog dialog(hstring const& text) {
        release();
        ContentDialog box;
        box.XamlRoot(root.XamlRoot());
        box.Title(box_value(window.Title()));
        box.Content(box_value(text));
        box.CloseButtonText(tr(L"CancelButton"));
        box.DefaultButton(ContentDialogButton::Close);
        dialogOpen = true;
        return box;
    }

    fire_and_forget message(hstring text) {
        if (dialogOpen) co_return;
        auto box = dialog(text);
        box.CloseButtonText(tr(L"GuestOK"));
        try { co_await box.ShowAsync(); } catch (...) {}
        dialogOpen = false;
    }

    fire_and_forget exportSummary() {
        if (dialogOpen) co_return;
        auto text = summary();
        auto box = dialog(ui::format(L"GuestExportText", {text}));
        box.PrimaryButtonText(tr(L"GuestExport"));
        ContentDialogResult response{};
        try { response = co_await box.ShowAsync(); } catch (...) {}
        dialogOpen = false;
        if (response != ContentDialogResult::Primary) co_return;
        wchar_t file[MAX_PATH] = L"WSM.txt";
        OPENFILENAMEW picker{sizeof(picker)};
        picker.hwndOwner = handle;
        picker.lpstrFile = file;
        picker.nMaxFile = MAX_PATH;
        picker.lpstrDefExt = L"txt";
        picker.Flags = OFN_NOCHANGEDIR | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;
        if (GetSaveFileNameW(&picker)) {
            std::ofstream output(fs::path(file), std::ios::binary);
            output << to_string(text);
            output.close();
            if (!output) message(tr(L"GuestSaveFailed"));
        }
    }

    fire_and_forget confirmClose() {
        if (dialogOpen || stopping) co_return;
        auto box = dialog(tr(L"GuestBackground"));
        box.Title(box_value(ui::format(L"GuestClose", {window.Title()})));
        box.PrimaryButtonText(tr(L"GuestCloseButton"));
        box.DefaultButton(ContentDialogButton::Primary);
        ContentDialogResult response{};
        try { response = co_await box.ShowAsync(); } catch (...) {}
        dialogOpen = false;
        if (response != ContentDialogResult::Primary || finished || stopping) co_return;
        // Keep the host, compositor and command dispatcher alive without a taskbar window.
        release();
        window.AppWindow().Hide();
    }

    fire_and_forget confirmStop() {
        if (dialogOpen || stopping) co_return;
        auto box = dialog(tr(state.presented ? L"GuestWarning" : L"GuestWarningBoot"));
        box.Title(box_value(window.Title()));
        box.PrimaryButtonText(tr(state.presented ? L"GuestForce" : L"GuestAbort"));
        ContentDialogResult response{};
        try { response = co_await box.ShowAsync(); } catch (...) {}
        dialogOpen = false;
        if (response == ContentDialogResult::Primary && !finished) {
            stopping = true;
            if (!host) {
                finish(2);
                co_return;
            }
            wsm_host_stop(host);
        }
    }
};
} // namespace

void winrt::Wsm::implementation::App::OnLaunched(Microsoft::UI::Xaml::LaunchActivatedEventArgs const&) {
    try {
        auto guest = std::make_shared<GuestWindow>();
        controller = guest;
        guest->open();
    } catch (...) {
        Exit();
    }
}

// Preserve the supervisor's status after the XAML dispatcher has drained.
// The standard generated entry point returns zero for every outcome.
int WINAPI wWinMain(HINSTANCE, HINSTANCE, PWSTR, int) {
    winrt::init_apartment(winrt::apartment_type::single_threaded);
    winrt::Microsoft::UI::Xaml::Application::Start([](auto&&) {
        winrt::make<winrt::Wsm::implementation::App>();
    });
    return guestResult;
}
