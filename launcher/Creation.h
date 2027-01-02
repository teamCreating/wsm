#pragma once
#include "Ui.h"

namespace ui {
hstring pickInstance(HWND owner);
void browse(HWND owner, TextBox const& target, bool file = false);

// A catalog entry identifies a particular manifest, even if its directory is replaced.
struct RuntimeRef {
    hstring path, id;

    static RuntimeRef from(JsonObject const& item) {
        return {item.GetNamedString(L"runtime"),item.GetNamedString(L"runtimeId")};
    }
};

struct Creation {
    virtual ~Creation() = default;
    virtual void show(RuntimeRef const& runtime) = 0;
    virtual void refresh() = 0;
};
hstring modelLabel(JsonObject const& item);
hstring versionLabel(JsonObject const& item);
std::shared_ptr<Creation> createWindow(Window const& launcher, hstring const& directory, RuntimeRef const& runtime,
    std::function<bool(RuntimeRef const&)> available,
    std::function<void(JsonObject const&)> complete, std::function<void()> closed);

struct FirmwarePage {
    virtual ~FirmwarePage() = default;
    virtual FrameworkElement content() const = 0;
    virtual void refresh(hstring const& directory, std::function<void()> ready = {}) = 0;
    virtual bool available(RuntimeRef const& runtime) const = 0;
    virtual bool canClose(std::function<void()> onPaused) = 0;
};
std::shared_ptr<FirmwarePage> firmwarePage(Window const& owner, hstring const& storage,
    std::function<void(RuntimeRef const&)> use, std::function<void()> changed);
}
