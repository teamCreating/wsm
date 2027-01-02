#pragma once
#include "pch.h"
#include "SessionChannel.h"
#include <winrt/Windows.Data.Json.h>
#include <winrt/Microsoft.UI.Windowing.h>
#include <winrt/Microsoft.UI.Dispatching.h>
#include <winrt/Windows.Graphics.h>

namespace ui {
using namespace winrt;
using namespace winrt::Microsoft::UI::Xaml;
using namespace winrt::Microsoft::UI::Xaml::Controls;
using namespace winrt::Windows::Data::Json;

hstring tr(hstring const& key);
hstring format(hstring const& key, std::initializer_list<hstring> args);
HWND hwnd(Window const& window);
HICON appIcon(int size);
void activate(Window const& window);
Windows::Foundation::IAsyncOperation<bool> openFolder(hstring path);
void centerWindow(Window const& window, Window const& launcher, int width, int height);
void animateNavigation(UIElement const& content, float fromX, float fromY);
FrameworkElement view(hstring const& key);
ContentDialog removalDialog(FrameworkElement const& root, bool permanent);
TitleBar windowFrame(Window const& window, FrameworkElement const& content, hstring const& title);

template<class T>
T find(FrameworkElement const& root, hstring const& name) {
    return root.FindName(name).as<T>();
}

JsonObject call(JsonObject const& req, std::function<void(std::string const&)> progress = {});
JsonObject op(hstring const& action);
void put(JsonObject const& obj, hstring const& key, hstring const& value);
hstring error(hstring const& code);
}
