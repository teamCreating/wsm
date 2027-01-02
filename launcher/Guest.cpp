#include "pch.h"
#include "App.xaml.h"
#include "Ui.h"
#include "Host.h"
#include "GuestKeyboard.h"
#include "SessionLog.h"

#include <winrt/Microsoft.UI.Input.h>
#include <winrt/Microsoft.UI.Xaml.Automation.h>
#include <winrt/Microsoft.UI.Xaml.Controls.Primitives.h>
#include <winrt/Microsoft.UI.Xaml.Input.h>
#include <winrt/Microsoft.UI.Xaml.Media.h>
#include <winrt/Windows.System.h>
#include <winrt/Windows.UI.h>
#include <winrt/Windows.UI.Core.h>
#include <microsoft.ui.xaml.media.dxinterop.h>
#include <commctrl.h>
#include <inspectable.h>
#include <shellscalingapi.h>
#include <algorithm>
#include <cmath>
#include <filesystem>
#include <fstream>
#include <future>
#include <optional>
#include <vector>

namespace ABI::Microsoft::UI::Input { struct IInputCursor; }
#include <Microsoft.UI.Input.InputCursor.Interop.h>

#pragma comment(lib, "gdi32.lib")
#pragma comment(lib, "shcore.lib")

namespace {
using namespace ui;
using namespace std::chrono_literals;
namespace mi = winrt::Microsoft::UI::Input;
namespace mw = winrt::Microsoft::UI::Windowing;
namespace fs = std::filesystem;
using Key = winrt::Windows::System::VirtualKey;
using ScrollBar = Controls::Primitives::ScrollBar;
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
    Border statusBar = find<Border>(root, L"StatusBar");
    TextBlock inputStatus = find<TextBlock>(root, L"InputStatus");
    Canvas imageArea = find<Canvas>(root, L"ImageArea");
    ScrollBar horizontal = find<ScrollBar>(root, L"HorizontalBar");
    ScrollBar vertical = find<ScrollBar>(root, L"VerticalBar");
    Viewbox picture = find<Viewbox>(root, L"Picture");
    SwapChainPanel panel = find<SwapChainPanel>(root, L"Panel");
    StackPanel progress;
    ProgressRing spinner;
    winrt::Microsoft::UI::Dispatching::DispatcherQueue queue = window.DispatcherQueue();
    winrt::Microsoft::UI::Dispatching::DispatcherQueueTimer timer = queue.CreateTimer();
    ToggleMenuFlyoutItem fitItem, pixelsItem, fullItem;
    wsm::GuestKeyboard keyboard;
    wsm::GuestKeys xamlKeys;
    bool exclusiveKeyboard{}, directed{}, pointerInside{};
    WsmHost* host{};
    std::future<int> run;
    std::future<Preview> preview;
    std::future<std::string> request;
    JsonObject prefs{nullptr};
    uint64_t lastFrame{}, started{}, generation{};
    wsm::SessionProgress state;
    SessionLog log;
    std::future<bool> logging;
    bool rotated{}, changed{};
    unsigned frameWidth{}, frameHeight{};
    int guestScale{1};
    enum class StopAction { End, Reset };
    std::optional<StopAction> stopping;
    bool discardPreview{}, reload{}, pixels{}, viewPending{}, fullscreen{}, dialogOpen{}, finished{};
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
        buildMenu();
        inputStatus.Text(tr(L"GuestDirectToInstance"));
        progress.Orientation(Orientation::Horizontal);
        progress.Spacing(8);
        progress.HorizontalAlignment(HorizontalAlignment::Center);
        progress.VerticalAlignment(VerticalAlignment::Center);
        progress.RequestedTheme(ElementTheme::Dark);
        progress.IsHitTestVisible(false);
        spinner.Width(16);
        spinner.Height(16);
        TextBlock status;
        status.Text(tr(L"Booting"));
        progress.Children().Append(spinner);
        progress.Children().Append(status);
        Automation::AutomationProperties::SetName(panel, tr(L"GuestPanel"));
        viewport.Children().Append(progress);
        inputEvents();
        connectBar(horizontal);
        connectBar(vertical);
        imageArea.SizeChanged([this](auto&&, auto const& e) {
            auto size = e.NewSize();
            imageArea.Clip().Rect({0, 0, size.Width, size.Height});
            positionPicture();
        });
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
        beginBoot();
        timer.Interval(66ms);
        timer.Tick([this](auto&&, auto&&) {
            try { tick(); }
            catch (...) {
                if (!host || !run.valid()) return finish(3);
                // An optional preview or settings failure cannot terminate a live desktop.
                if (!dialogOpen) message(tr(L"GuestSettingsError"), error(L"store_unavailable"));
            }
        });
        timer.Start();
    }

    void beginBoot() {
        ++generation;
        started = GetTickCount64();
        FILETIME time{};
        GetSystemTimeAsFileTime(&time);
        log = {};
        log.boot = (uint64_t(time.dwHighDateTime) << 32 | time.dwLowDateTime) / 10000;
        rotated = changed = false;
        state.presented = false;
        pointerInside = false;
        frameWidth = frameHeight = 0;
        horizontal.Visibility(Visibility::Collapsed);
        vertical.Visibility(Visibility::Collapsed);
        horizontal.Value(0);
        vertical.Value(0);
        lastFrame = 0;
        progress.Visibility(Visibility::Visible);
        spinner.IsActive(true);
        prefs = nullptr;
        reload = false;
        requestSettings(op(L"list"));
    }

    void requestSettings(JsonObject const& command) {
        auto json = to_string(command.Stringify());
        request = std::async(std::launch::async, [json] { return wsm::request(json); });
    }

    void applyView(bool originalPixels) {
        pixels = originalPixels;
        updateChecks();
        layout();
    }

    void changeView(bool originalPixels) {
        applyView(originalPixels);
        // Keep only the latest selection while another write or refresh is in flight.
        viewPending = request.valid();
        if (!prefs || viewPending) return;
        hstring value = pixels ? L"pixels" : L"fit";
        if (prefs.GetNamedString(L"view") == value) return;
        auto command = op(L"rename");
        put(command, L"id", id);
        put(command, L"view", value);
        command.SetNamedValue(L"base", prefs);
        command.SetNamedValue(L"revision", prefs.GetNamedValue(L"revision"));
        requestSettings(command);
    }

    void refresh() {
        JsonObject data{nullptr};
        try { data = JsonObject::Parse(to_hstring(request.get())); }
        catch (...) {
            if (!prefs) return finish(3);
            viewPending = false;
            applyView(prefs.GetNamedString(L"view") == L"pixels");
            message(tr(L"GuestSettingsError"), error(L"store_unavailable"));
            return;
        }
        if (!data.GetNamedBoolean(L"ok")) {
            if (!prefs) return finish(3);
            viewPending = false;
            applyView(prefs.GetNamedString(L"view") == L"pixels");
            message(tr(L"GuestSettingsError"), error(data.GetNamedString(L"error")));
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
            exclusiveKeyboard = item.GetNamedBoolean(L"exclusiveKeyboard", true);
            if (directed && exclusiveKeyboard != keyboard.active()) release();
            state.revision = uint64_t(prefs.GetNamedNumber(L"revision"));
            title(item.GetNamedString(L"name"));
            if (viewPending) changeView(pixels);
            else applyView(item.GetNamedString(L"view") == L"pixels");
            if (changed && host) message(tr(L"GuestDisplayChanged"), tr(L"GuestRestartNeeded"));
            return;
        }
        if (!host) return finish(3);
    }

    void start() {
        bool follow = prefs.GetNamedString(L"displayPolicy") == L"follow";
        auto scale = prefs.GetNamedString(L"guestScale");
        int w = int(std::round(follow ? viewport.ActualWidth() : prefs.GetNamedNumber(L"width")));
        int h = int(std::round(follow ? viewport.ActualHeight() : prefs.GetNamedNumber(L"height")));
        bool automatic = scale == L"auto" && viewport.XamlRoot().RasterizationScale() >= 1.5 && w <= 1920 && h <= 1080;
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
        if (ready(run) || (stopping && !host)) {
            if (preview.valid()) {
                if (!ready(preview)) return;
                preview = {};
            }
            // Let a pending settings write finish before reading the next boot's mode.
            if (stopping == StopAction::Reset && request.valid() && !ready(request)) return;
            return finish(host ? run.get() : 2);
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
        release();
        if (state.presented) placement.save(handle, fullscreen, frameWidth, frameHeight, guestScale, true);
        if (host && code != 4) record(true);
        if (host) {
            panel.as<::ISwapChainPanelNative>()->SetSwapChain(nullptr);
            wsm_host_destroy(host);
            host = nullptr;
        }
        // Only a confirmed reset may start another host. The old run has
        // drained its workers and released the volume lock by this point.
        if (code == 2 && stopping == StopAction::Reset) {
            stopping.reset();
            panel.as<IUIElementProtected>().ProtectedCursor(nullptr);
            sourceCursor.reset();
            scaledCursor.reset();
            cursorReady = false;
            beginBoot();
            return;
        }
        guestResult = code;
        finished = true;
        timer.Stop();
        window.Close();
    }

    static bool bind(void* context, IUnknown* chain, unsigned w, unsigned h) noexcept try {
        auto self = static_cast<GuestWindow*>(context);
        com_ptr<IDXGISwapChain> swap;
        if (chain) check_hresult(chain->QueryInterface(IID_PPV_ARGS(swap.put())));
        auto reply = std::make_shared<std::promise<bool>>();
        auto result = reply->get_future();
        if (!self->queue.TryEnqueue([self, swap, reply, w, h, boot = self->generation] {
            try {
                if (boot != self->generation || self->stopping || self->finished) {
                    reply->set_value(false);
                    return;
                }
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
                // Preserve the entire surface at native size. WinUI composites the
                // Viewbox transform in a single bilinear pass over the swap chain.
                self->panel.Width(w);
                self->panel.Height(h);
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
        self->queue.TryEnqueue([self, copy, boot = self->generation] {
            if (boot != self->generation || self->stopping || self->finished) return;
            self->sourceCursor = copy;
            self->cursorReady = true;
            self->cursorScale = 0;
            self->layout();
        });
    } catch (...) {}

    void updateCursor(double factor) noexcept try {
        if (!directed || !cursorReady || factor == cursorScale) return;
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

    static bool wheelOnBar(ScrollBar const& bar, double x, double y, int delta, bool sideways) {
        if (bar.Visibility() != Visibility::Visible || x < 0 || x >= bar.ActualWidth() ||
            y < 0 || y >= bar.ActualHeight()) return false;
        double ticks = delta / double(WHEEL_DELTA);
        double amount = ticks * bar.SmallChange() * (sideways ? 3 : -3);
        bar.Value(std::clamp(bar.Value() + amount, 0., bar.Maximum()));
        return true;
    }

    void connectBar(ScrollBar const& bar) {
        bar.ValueChanged([this](auto&&, auto&&) { positionPicture(); });
        // No ScrollViewer around the guest. Only these two controls can pan it.
        bar.PointerWheelChanged([](winrt::Windows::Foundation::IInspectable const& source,
                                   Input::PointerRoutedEventArgs const& e) {
            auto sender = source.as<ScrollBar>();
            auto point = e.GetCurrentPoint(sender);
            auto pos = point.Position();
            auto p = point.Properties();
            e.Handled(wheelOnBar(sender, pos.X, pos.Y, p.MouseWheelDelta(), p.IsHorizontalMouseWheel()));
        });
    }

    // Legacy wheel messages sent to the focused HWND can bypass XAML routing.
    // Hit-test the screen position in the same units as the XAML pointer path.
    bool windowWheel(WPARAM w, LPARAM l, bool sideways) {
        if (!pixels || dialogOpen || stopping || !state.presented) return false;
        POINT p{short(LOWORD(l)), short(HIWORD(l))};
        if (!ScreenToClient(handle, &p)) return false;
        double dpi = viewport.XamlRoot().RasterizationScale();
        for (auto const& bar : {horizontal, vertical}) {
            if (bar.Visibility() != Visibility::Visible) continue;
            auto origin = bar.TransformToVisual(window.Content()).TransformPoint({0, 0});
            if (wheelOnBar(bar, p.x / dpi - origin.X, p.y / dpi - origin.Y,
                           GET_WHEEL_DELTA_WPARAM(w), sideways)) return true;
        }
        return false;
    }

    void positionPicture() {
        if (!frameWidth || !frameHeight) return;
        double dpi = viewport.XamlRoot().RasterizationScale();
        auto offset = [dpi](double space, double scroll) {
            return (std::max(0., std::floor(space * dpi / 2)) - std::round(scroll)) / dpi;
        };
        Canvas::SetLeft(picture, offset(imageArea.ActualWidth() - picture.Width(), horizontal.Value()));
        Canvas::SetTop(picture, offset(imageArea.ActualHeight() - picture.Height(), vertical.Value()));
    }

    void layout() {
        if (!frameWidth || !frameHeight || viewport.ActualWidth() <= 0 || viewport.ActualHeight() <= 0) return;
        double dpi = viewport.XamlRoot().RasterizationScale();
        double width = std::round(viewport.ActualWidth() * dpi);
        double height = std::round(viewport.ActualHeight() * dpi);
        double fit = pixels ? 1.0 : std::min(width / frameWidth, height / frameHeight);
        picture.Width(std::round(frameWidth * fit) / dpi);
        picture.Height(std::round(frameHeight * fit) / dpi);
        // One bar can make the other necessary. Start from the whole viewport
        // so both disappear as soon as the unscaled picture fits again.
        bool x = pixels && frameWidth > width, y = pixels && frameHeight > height;
        x |= y && frameWidth > width - std::round(vertical.Width() * dpi);
        y |= x && frameHeight > height - std::round(horizontal.Height() * dpi);
        auto configure = [dpi](ScrollBar const& bar, bool visible, double size, double page) {
            page = std::max(0., page);
            bar.Visibility(visible ? Visibility::Visible : Visibility::Collapsed);
            bar.Maximum(visible ? size - page : 0);
            bar.ViewportSize(page);
            bar.SmallChange(16 * dpi);
            bar.LargeChange(page);
            if (!visible) bar.Value(0);
        };
        configure(horizontal, x, frameWidth, width - (y ? std::round(vertical.Width() * dpi) : 0));
        configure(vertical, y, frameHeight, height - (x ? std::round(horizontal.Height() * dpi) : 0));
        positionPicture();
        updateCursor(fit);
    }

    void send(UINT message, WPARAM w = 0, LPARAM l = 0) {
        if (!host || stopping || !state.presented) return;
        double dpi = viewport.XamlRoot().RasterizationScale();
        int width = int(std::round(picture.ActualWidth() * dpi));
        int height = int(std::round(picture.ActualHeight() * dpi));
        wsm_host_input(host, message, w, l, width, height);
    }

    void release() {
        keyboard.release();
        xamlKeys.held.reset();
        if (!directed) return;
        directed = false;
        send(WM_KILLFOCUS);
        panel.ReleasePointerCaptures();
        panel.as<IUIElementProtected>().ProtectedCursor(nullptr);
        cursorScale = 0;
        inputStatus.Text(tr(L"GuestDirectToInstance"));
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

    void directToGuest(bool explicitRequest) {
        if (directed || !state.presented || stopping || dialogOpen || finished ||
            GetActiveWindow() != handle || IsIconic(handle) || !IsWindowVisible(handle)) return;
        focusGuest();
        if (panel.FocusState() == FocusState::Unfocused) return;
        if (exclusiveKeyboard && !keyboard.acquire(handle)) {
            if (explicitRequest) message(tr(L"GuestKeyboardUnavailable"), tr(L"GuestKeyboardUnavailableText"));
            return;
        }
        directed = true;
        xamlKeys.held.reset();
        inputStatus.Text(tr(L"GuestDirectToHost"));
        layout();
    }

    void key(Input::KeyRoutedEventArgs const& e, bool down) {
        if (dialogOpen) return;
        // Avoid duplicate delivery if XAML sees a key during acquisition.
        if (keyboard.active()) {
            e.Handled(true);
            return;
        }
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
        auto key = status.ScanCode | (status.IsExtendedKey ? 0x80u : 0u);
        if (xamlKeys.update(key, down) == wsm::GuestKeys::Action::ToggleInput && !status.WasKeyDown) {
            if (directed) release();
            else directToGuest(true);
            e.Handled(true);
            return;
        }
        if (!directed) return;
        if (value == Key::LeftWindows || value == Key::RightWindows ||
            (GetKeyState(VK_LWIN) & 0x8000) || (GetKeyState(VK_RWIN) & 0x8000) ||
            (status.IsMenuKeyDown && (value == Key::F4 || value == Key::Tab || value == Key::Space))) {
            release();
            return;
        }
        send(down ? WM_KEYDOWN : WM_KEYUP, 0, wsm::keyScan(key));
        e.Handled(true);
    }

    void leavePicture() {
        pointerInside = false;
        release();
    }

    void pointer(Input::PointerRoutedEventArgs const& e, bool wheel = false) {
        if (!host || stopping || !state.presented || dialogOpen) return;
        auto visible = e.GetCurrentPoint(imageArea).Position();
        auto point = e.GetCurrentPoint(picture);
        auto position = point.Position();
        if (visible.X < 0 || visible.X >= imageArea.ActualWidth() ||
            visible.Y < 0 || visible.Y >= imageArea.ActualHeight() ||
            position.X < 0 || position.X >= picture.ActualWidth() ||
            position.Y < 0 || position.Y >= picture.ActualHeight()) {
            leavePicture();
            return;
        }
        auto p = point.Properties();
        // Ctrl+Alt releases input even while the pointer remains over the image.
        // Only a new entry, a click or another Ctrl+Alt can reclaim it.
        if (!pointerInside) {
            pointerInside = true;
            directToGuest(false);
        }
        if (wheel) {
            if (!directed) return;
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
            directToGuest(true);
            if (directed) panel.CapturePointer(e.Pointer());
        }
        if (!directed) return;
        double dpi = viewport.XamlRoot().RasterizationScale();
        auto x = int(position.X * dpi);
        auto y = int(position.Y * dpi);
        send(message, MAKEWPARAM(mask, extra), MAKELPARAM(x, y));
        if (!mask && message != WM_MOUSEMOVE) panel.ReleasePointerCapture(e.Pointer());
        e.Handled(true);
    }

    void readKeyboard() {
        if (!keyboard.active()) return;
        if (GetActiveWindow() != handle || panel.FocusState() == FocusState::Unfocused ||
            !state.presented || dialogOpen || stopping || finished) return release();
        using Action = wsm::GuestKeys::Action;
        if (!keyboard.drain([this](Action action, LPARAM scan, bool down) {
            switch (action) {
            case Action::Menu: focusMenu(); break;
            case Action::ToggleInput: release(); break;
            case Action::Fullscreen: toggleFull(); break;
            case Action::Forward: send(down ? WM_KEYDOWN : WM_KEYUP, 0, scan); break;
            case Action::Ignore: break;
            }
        })) release();
    }

    static LRESULT CALLBACK inputMessage(HWND hwnd, UINT msg, WPARAM w, LPARAM l,
                                         UINT_PTR id, DWORD_PTR context) {
        auto& self = *reinterpret_cast<GuestWindow*>(context);
        try {
            if ((msg == WM_MOUSEWHEEL || msg == WM_MOUSEHWHEEL) &&
                self.windowWheel(w, l, msg == WM_MOUSEHWHEEL)) return 0;
            if (msg == wsm::GuestKeyboard::ready) self.readKeyboard();
            if (msg == WM_ENTERSIZEMOVE || msg == WM_ENTERMENULOOP) self.release();
        } catch (...) {
            try { self.release(); } catch (...) {}
        }
        if (msg == wsm::GuestKeyboard::ready) return 0;
        if (msg == WM_NCDESTROY) RemoveWindowSubclass(hwnd, inputMessage, id);
        return DefSubclassProc(hwnd, msg, w, l);
    }

    void inputEvents() {
        check_bool(SetWindowSubclass(handle, inputMessage, 1, reinterpret_cast<DWORD_PTR>(this)));
        root.PreviewKeyDown([this](auto&&, auto const& e) { key(e, true); });
        root.PreviewKeyUp([this](auto&&, auto const& e) { key(e, false); });
        panel.PointerEntered([this](auto&&, auto&&) {
            if (state.presented && !dialogOpen) {
                pointerInside = true;
                directToGuest(false);
            }
        });
        panel.PointerMoved([this](auto&&, auto const& e) { pointer(e); });
        panel.PointerPressed([this](auto&&, auto const& e) { pointer(e); });
        panel.PointerReleased([this](auto&&, auto const& e) { pointer(e); });
        panel.PointerWheelChanged([this](auto&&, auto const& e) { pointer(e, true); });
        panel.PointerExited([this](auto&&, auto&&) { leavePicture(); });
        panel.PointerCanceled([this](auto&&, auto&&) { leavePicture(); });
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
            window.SetTitleBar(nullptr);
            window.ExtendsContentIntoTitleBar(false);
            window.AppWindow().SetPresenter(mw::AppWindowPresenterKind::FullScreen);
        } else {
            window.AppWindow().SetPresenter(previous);
            previous = nullptr;
            window.ExtendsContentIntoTitleBar(true);
            window.SetTitleBar(caption);
        }
        caption.Visibility(fullscreen ? Visibility::Collapsed : Visibility::Visible);
        menu.Visibility(fullscreen ? Visibility::Collapsed : Visibility::Visible);
        statusBar.Visibility(fullscreen ? Visibility::Collapsed : Visibility::Visible);
        updateChecks();
        focusGuest();
    }

    void updateChecks() {
        fullItem.IsChecked(fullscreen);
        fitItem.IsChecked(!pixels);
        pixelsItem.IsChecked(pixels);
    }

    void launch(bool edit) {
        release();
        if (!wsm::openLauncher(edit)) message(tr(L"GuestLaunchFailed"), tr(L"GuestLaunchFailedText"));
    }

    void buildMenu() {
        auto group = [this](hstring const& key) {
            MenuBarItem item;
            item.Title(tr(key));
            Automation::AutomationProperties::SetAutomationId(item, key);
            menu.Items().Append(item);
            return item;
        };
        auto action = [](auto const& parent, hstring const& label, auto invoke) {
            MenuFlyoutItem item;
            item.Text(tr(label));
            Automation::AutomationProperties::SetAutomationId(item, label);
            item.Click([invoke](auto&&, auto&&) { invoke(); });
            parent.Items().Append(item);
            return item;
        };
        auto instance = group(L"GuestInstance");
        action(instance, L"GuestReturn", [this] { launch(false); });
        action(instance, L"GuestDetails", [this] { launch(true); });
        instance.Items().Append(MenuFlyoutSeparator());
        action(instance, L"GuestReset", [this] { confirmStop(StopAction::Reset); });
        action(instance, L"GuestEnd", [this] { confirmStop(StopAction::End); });

        auto display = group(L"GuestDisplay");
        auto toggle = [&](ToggleMenuFlyoutItem const& item, hstring const& label, auto invoke) {
            item.Text(tr(label));
            Automation::AutomationProperties::SetAutomationId(item, label);
            item.Click([invoke](auto&&, auto&&) { invoke(); });
            display.Items().Append(item);
        };
        toggle(fitItem, L"FitLabel", [this] { changeView(false); });
        toggle(pixelsItem, L"PixelsLabel", [this] { changeView(true); });
        toggle(fullItem, L"GuestFull", [this] { toggleFull(); });
        fullItem.KeyboardAcceleratorTextOverride(tr(L"GuestF11"));

        auto input = group(L"GuestInput");
        action(input, L"GuestMapping", [this] { message(tr(L"GuestMappingTitle"), view(L"GuestKeyMapping")); });

        auto help = group(L"GuestHelp");
        action(help, L"GuestInstructions", [this] { message(tr(L"GuestInstructions"), tr(L"GuestInstructionsText")); });
        action(help, L"GuestAbout", [this] { message(tr(L"GuestAbout"), tr(L"GuestAboutText")); });
    }

    ContentDialog dialog(hstring const& heading, winrt::Windows::Foundation::IInspectable const& content,
                         hstring const& action = {}) {
        release();
        ContentDialog box;
        box.XamlRoot(root.XamlRoot());
        box.Title(box_value(heading));
        box.Content(content);
        box.PrimaryButtonText(action.empty() ? tr(L"GuestOK") : action);
        if (!action.empty()) box.CloseButtonText(tr(L"CancelButton"));
        box.DefaultButton(ContentDialogButton::Primary);
        dialogOpen = true;
        return box;
    }

    fire_and_forget message(hstring heading, auto content) {
        if (dialogOpen) co_return;
        auto box = dialog(heading, box_value(content));
        try { co_await box.ShowAsync(); } catch (...) {}
        dialogOpen = false;
    }

    fire_and_forget confirmClose() {
        if (dialogOpen || stopping) co_return;
        auto box = dialog(ui::format(L"GuestClose", {window.Title()}),
                          box_value(tr(L"GuestBackground")), tr(L"GuestCloseButton"));
        ContentDialogResult response{};
        try { response = co_await box.ShowAsync(); } catch (...) {}
        dialogOpen = false;
        if (response != ContentDialogResult::Primary || finished || stopping) co_return;
        // Keep the host, compositor and command dispatcher alive without a taskbar window.
        release();
        window.AppWindow().Hide();
    }

    fire_and_forget confirmStop(StopAction action) {
        if (dialogOpen || stopping || finished) co_return;
        release();
        dialogOpen = true;
        bool reset = action == StopAction::Reset;
        auto command = op(L"guestConfirmation");
        put(command,L"action",reset ? L"reset" : L"end");
        // Another guest window may have saved this preference since boot.
        apartment_context ui;
        co_await resume_background();
        auto result = call(command);
        co_await ui;
        if (finished) co_return;
        if (!result.GetNamedBoolean(L"skip",false)) {
            auto prompt = view(L"GuestStopPrompt");
            find<TextBlock>(prompt,L"Warning").Text(tr(reset ? L"GuestResetWarning" : L"GuestEndWarning"));
            auto skip = find<CheckBox>(prompt,L"SkipConfirmation");
            auto heading = reset ? ui::format(L"GuestResetTitle", {window.Title()})
                                 : ui::format(L"GuestEndTitle", {window.Title()});
            auto box = dialog(heading, prompt, tr(reset ? L"GuestReset" : L"GuestEnd"));
            ContentDialogResult response{};
            try { response = co_await box.ShowAsync(); } catch (...) {}
            if (response != ContentDialogResult::Primary || finished) {
                dialogOpen = false;
                co_return;
            }
            if (skip.IsChecked().Value()) {
                command.SetNamedValue(L"skip",JsonValue::CreateBooleanValue(true));
                co_await resume_background();
                call(command);
                co_await ui;
                if (finished) co_return;
            }
        }
        dialogOpen = false;
        stopping = action;
        if (host) wsm_host_stop(host);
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
