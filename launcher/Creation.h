#pragma once
#include "Ui.h"

namespace ui {
hstring pickInstance(HWND owner);
void browse(HWND owner, TextBox const& target, bool file = false);

struct Creation {
    virtual ~Creation() = default;
    virtual void show(hstring const& runtime) = 0;
};
std::shared_ptr<Creation> createWindow(Window const& launcher, hstring const& directory, hstring const& runtime,
    std::function<void(JsonObject const&)> complete, std::function<void()> closed);

struct FirmwarePage {
    virtual ~FirmwarePage() = default;
    virtual FrameworkElement content() const = 0;
    virtual void refresh(hstring const& directory) = 0;
    virtual bool canClose() = 0;
};
std::shared_ptr<FirmwarePage> firmwarePage(Window const& owner, hstring const& storage,
    std::function<void(hstring const&)> use);
}
