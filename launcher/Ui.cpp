#include "Ui.h"
#include "resource.h"
#include <microsoft.ui.xaml.window.h>
#include <winrt/Microsoft.UI.Composition.h>
#include <winrt/Microsoft.Windows.ApplicationModel.Resources.h>
#include <winrt/Microsoft.UI.Xaml.Media.h>
#include <winrt/Windows.Storage.h>
#include <winrt/Windows.System.h>
#include <winrt/Windows.UI.ViewManagement.h>
#include <algorithm>

namespace ui {
hstring tr(hstring const& key) {
    static thread_local Microsoft::Windows::ApplicationModel::Resources::ResourceLoader loader;
    return loader.GetString(key);
}

// Only the template is parsed. User names and paths can themselves contain braces.
hstring format(hstring const& key, std::initializer_list<hstring> args) {
    std::wstring source{tr(key)}, result;
    for (size_t i = 0; i < source.size();) {
        if (source[i] == L'{' && i + 2 < source.size() && source[i+2] == L'}' &&
            source[i+1] >= L'0' && size_t(source[i+1] - L'0') < args.size()) {
            result += args.begin()[source[i+1] - L'0'];
            i += 3;
        } else result += source[i++];
    }
    return hstring{result};
}

HWND hwnd(Window const& window) {
    HWND h{};
    check_hresult(window.as<IWindowNative>()->get_WindowHandle(&h));
    return h;
}

// The window and notification area borrow shared handles for the life of the process.
HICON appIcon(int size) {
    return static_cast<HICON>(LoadImageW(GetModuleHandleW(nullptr), MAKEINTRESOURCEW(IDI_WSM),
        IMAGE_ICON, size, size, LR_SHARED));
}

void activate(Window const& window) {
    auto h = hwnd(window);
    if (IsIconic(h)) ShowWindow(h, SW_RESTORE);
    window.Activate();
    SetForegroundWindow(h);
}

Windows::Foundation::IAsyncOperation<bool> openFolder(hstring path) {
    try {
        auto folder = co_await Windows::Storage::StorageFolder::GetFolderFromPathAsync(path);
        co_return co_await Windows::System::Launcher::LaunchFolderAsync(folder);
    } catch (hresult_error const&) {
        co_return false;
    }
}

// Use the launcher only as a placement reference. The new window must remain
// independent when the launcher is minimized or closed.
void centerWindow(Window const& window, Window const& launcher, int width, int height) {
    auto anchor = launcher ? hwnd(launcher) : hwnd(window);
    auto dpi = GetDpiForWindow(anchor);
    auto w = MulDiv(width, dpi, 96);
    auto h = MulDiv(height, dpi, 96);
    MONITORINFO monitor{sizeof(monitor)};
    if (!GetMonitorInfoW(MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST), &monitor)) {
        window.AppWindow().Resize({w, h});
        return;
    }
    auto const& work = monitor.rcWork;
    w = std::min(w, int(work.right - work.left));
    h = std::min(h, int(work.bottom - work.top));
    RECT bounds{};
    if (!launcher || IsIconic(anchor) || !GetWindowRect(anchor, &bounds)) bounds = work;
    int x = bounds.left + (bounds.right - bounds.left - w) / 2;
    int y = bounds.top + (bounds.bottom - bounds.top - h) / 2;
    x = std::clamp(x, int(work.left), int(work.right) - w);
    y = std::clamp(y, int(work.top), int(work.bottom) - h);
    window.AppWindow().MoveAndResize({x, y, w, h});
}

void animateNavigation(UIElement const& content, float fromX, float fromY) {
    using namespace std::chrono_literals;
    if (!Windows::UI::ViewManagement::UISettings().AnimationsEnabled()) return;

    // Starting another animation on the same property replaces the previous
    // one. Navigation never waits for an outgoing page or a completion callback.
    auto compositor = Media::CompositionTarget::GetCompositorForCurrentThread();
    auto ease = compositor.CreateCubicBezierEasingFunction({0.1f, 0.8f}, {0.25f, 1.0f});
    auto slide = compositor.CreateVector3KeyFrameAnimation();
    slide.Target(L"Translation");
    slide.Duration(240ms);
    slide.InsertKeyFrame(0, {fromX, fromY, 0});
    slide.InsertKeyFrame(1, {0, 0, 0}, ease);
    auto fade = compositor.CreateScalarKeyFrameAnimation();
    fade.Target(L"Opacity");
    fade.Duration(160ms);
    fade.InsertKeyFrame(0, 0);
    fade.InsertKeyFrame(1, 1, ease);
    content.StartAnimation(slide);
    content.StartAnimation(fade);
}

FrameworkElement view(hstring const& key) {
    auto t = Application::Current().Resources().Lookup(box_value(key)).as<DataTemplate>();
    return t.LoadContent().as<FrameworkElement>();
}

ContentDialog removalDialog(FrameworkElement const& root, bool permanent) {
    auto dialog = permanent ? view(L"DeleteDialog").as<ContentDialog>() : ContentDialog{};
    dialog.XamlRoot(root.XamlRoot());
    dialog.PrimaryButtonText(tr(permanent ? L"DeleteButton" : L"RemoveButton"));
    dialog.CloseButtonText(tr(L"CancelButton"));
    dialog.DefaultButton(ContentDialogButton::Primary);
    return dialog;
}

TitleBar windowFrame(Window const& window, FrameworkElement const& content, hstring const& title) {
    auto root = view(L"WindowChrome");
    auto caption = find<TitleBar>(root,L"Caption");
    find<ContentPresenter>(root,L"Body").Content(content);
    window.ExtendsContentIntoTitleBar(true);
    window.SystemBackdrop(Media::MicaBackdrop());
    window.Content(root);
    window.SetTitleBar(caption);
    // Native caption buttons don't inherit the XAML title bar's theme.
    auto syncTheme = [bar = window.AppWindow().TitleBar()](FrameworkElement const& sender, auto&&) {
        using Microsoft::UI::Windowing::TitleBarTheme;
        bar.PreferredTheme(sender.ActualTheme() == ElementTheme::Dark ? TitleBarTheme::Dark : TitleBarTheme::Light);
    };
    syncTheme(caption, nullptr);
    caption.ActualThemeChanged(syncTheme);

    auto handle = hwnd(window);
    auto dpi = GetDpiForWindow(handle);
    auto smallIcon = appIcon(GetSystemMetricsForDpi(SM_CXSMICON, dpi));
    auto largeIcon = appIcon(GetSystemMetricsForDpi(SM_CXICON, dpi));
    SendMessageW(handle, WM_SETICON, ICON_SMALL, reinterpret_cast<LPARAM>(smallIcon));
    SendMessageW(handle, WM_SETICON, ICON_BIG, reinterpret_cast<LPARAM>(largeIcon));
    window.Title(title);
    caption.Title(title);
    return caption;
}

void put(JsonObject const& obj, hstring const& key, hstring const& value) {
    obj.SetNamedValue(key, JsonValue::CreateStringValue(value));
}

JsonObject op(hstring const& action) {
    JsonObject obj;
    put(obj, L"op", action);
    return obj;
}

JsonObject call(JsonObject const& req, std::function<void(std::string const&)> progress) {
    try {
        return JsonObject::Parse(to_hstring(wsm::request(to_string(req.Stringify()), std::move(progress))));
    } catch (std::runtime_error const& e) {
        JsonObject result;
        result.SetNamedValue(L"ok", JsonValue::CreateBooleanValue(false));
        put(result, L"error", to_hstring(e.what()));
        return result;
    } catch (...) {
        JsonObject result;
        result.SetNamedValue(L"ok", JsonValue::CreateBooleanValue(false));
        put(result, L"error", L"store_unavailable");
        return result;
    }
}

hstring error(hstring const& code) {
    try {
        auto s = tr(L"Error_" + code);
        if (!s.empty()) return s;
    } catch (hresult_error const&) {}
    return tr(L"Error_library_error");
}
}
