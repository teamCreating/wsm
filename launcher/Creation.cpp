#include "Creation.h"
#include <vector>
#include <shobjidl.h>
#include <algorithm>
#include <winrt/Microsoft.UI.Xaml.Automation.h>
#include <winrt/Microsoft.UI.Xaml.Controls.Primitives.h>
#include <winrt/Microsoft.UI.Xaml.Input.h>
#include <winrt/Windows.Data.Text.h>
#include <winrt/Windows.System.h>

namespace ui {
static hstring pickPath(HWND owner, bool file, hstring const& title = {}) {
    com_ptr<IFileOpenDialog> dialog;
    check_hresult(CoCreateInstance(CLSID_FileOpenDialog, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(dialog.put())));
    DWORD flags{};
    check_hresult(dialog->GetOptions(&flags));
    check_hresult(dialog->SetOptions(flags | FOS_FORCEFILESYSTEM | FOS_DONTADDTORECENT |
        (file ? FOS_FILEMUSTEXIST : FOS_PICKFOLDERS)));
    if (!title.empty()) check_hresult(dialog->SetTitle(title.c_str()));
    if (file) {
        auto label = tr(L"FilePath");
        COMDLG_FILTERSPEC filter{label.c_str(), L"*.ipsw"};
        check_hresult(dialog->SetFileTypes(1, &filter));
    }
    auto result = dialog->Show(owner);
    if (result == HRESULT_FROM_WIN32(ERROR_CANCELLED)) return {};
    check_hresult(result);
    com_ptr<IShellItem> item;
    check_hresult(dialog->GetResult(item.put()));
    PWSTR path{};
    check_hresult(item->GetDisplayName(SIGDN_FILESYSPATH, &path));
    std::unique_ptr<wchar_t, decltype(&CoTaskMemFree)> release(path, CoTaskMemFree);
    return hstring{path};
}

hstring pickInstance(HWND owner) {
    return pickPath(owner,false,tr(L"PickInstance"));
}

void browse(HWND owner, TextBox const& target, bool file) {
    auto path = pickPath(owner,file);
    if (!path.empty()) target.Text(path);
}

hstring modelLabel(JsonObject const& item) {
    auto model = item.GetNamedString(L"model",item.GetNamedString(L"board",L""));
    auto variant = item.GetNamedString(L"variant",L"");
    return variant.empty() ? model : format(L"ModelVariant",{model,variant});
}

hstring versionLabel(JsonObject const& item) {
    return format(L"CurrentVersion",{item.GetNamedString(L"version"),item.GetNamedString(L"build")});
}

namespace {
struct InstanceForm : Creation, std::enable_shared_from_this<InstanceForm> {
    Window window;
    FrameworkElement root = view(L"Create");
    TextBox name = find<TextBox>(root,L"Name"), storage = find<TextBox>(root,L"Storage");
    TeachingTip nameTip = find<TeachingTip>(root,L"NameTip");
    ComboBox choice = find<ComboBox>(root,L"FirmwareChoice");
    TeachingTip firmwareTip = find<TeachingTip>(root,L"FirmwareTip");
    Button submit = find<Button>(root,L"Create");
    InfoBar message = find<InfoBar>(root,L"Error");
    std::function<bool(RuntimeRef const&)> available;
    std::function<void(JsonObject const&)> complete;
    RuntimeRef preferred;
    std::vector<RuntimeRef> options;
    uint64_t generation{};
    bool busy{}, updating{}, closed{}, catalogError{}, catalogLoaded{};

    void show(RuntimeRef const& prepared) override {
        if (!busy) {
            if (!prepared.path.empty()) preferred = prepared;
            refresh();
        }
        activate(window);
    }

    void fail(hstring const& code) {
        catalogError = false;
        if (code == L"invalid_name") {
            message.IsOpen(false);
            name.Focus(FocusState::Programmatic);
            nameTip.IsOpen(true);
            return;
        }
        message.Message(error(code));
        message.IsOpen(true);
        if (code == L"invalid_storage") storage.Focus(FocusState::Programmatic);
    }

    void selection() {
        if (updating || closed) return;
        int index = choice.SelectedIndex();
        bool selected = index >= 0 && size_t(index) < options.size() && available(options[index]);
        auto path = find<TextBlock>(root,L"FirmwarePath");
        path.Visibility(selected ? Visibility::Visible : Visibility::Collapsed);
        if (selected) {
            preferred = options[index];
            path.Text(preferred.path);
            submit.ClearValue(Control::BackgroundProperty());
        }
        submit.IsEnabled(selected && !busy);
    }

    void refresh() override { reload(); }

    fire_and_forget reload() {
        if (closed || busy) co_return;
        auto alive = shared_from_this();
        auto token = ++generation;
        // A recheck must invalidate even an already-open form immediately.
        int index = choice.SelectedIndex();
        if (index >= 0 && (size_t(index) >= options.size() || options[index].path != preferred.path ||
                           options[index].id != preferred.id || !available(preferred))) {
            choice.SelectedIndex(-1);
            submit.IsEnabled(false);
        }
        apartment_context ui;
        co_await resume_background();
        auto result = call(op(L"catalog"));
        co_await ui;
        if (closed || busy || token != generation) co_return;
        updating = true;
        options.clear();
        choice.Items().Clear();
        int selected = -1;
        if (result.GetNamedBoolean(L"ok")) {
            if (std::exchange(catalogError,false)) message.IsOpen(false);
            auto runtimes = result.GetNamedArray(L"runtimes");
            // Don't repeat a dismissed tip on refresh or suggest adding a system during a recheck.
            if (runtimes.Size()) firmwareTip.IsOpen(false);
            else if (!catalogLoaded) firmwareTip.IsOpen(true);
            catalogLoaded = true;
            for (auto const& value : runtimes) {
                auto item = value.GetObject();
                auto ref = RuntimeRef::from(item);
                if (!item.GetNamedBoolean(L"ready",true) || !available(ref)) continue;
                if (ref.path == preferred.path && ref.id == preferred.id) selected = int(options.size());
                options.push_back(ref);
                auto label = format(L"FirmwareLabel",{modelLabel(item),versionLabel(item)});
                ComboBoxItem option;
                option.Content(box_value(label));
                ToolTipService::SetToolTip(option,box_value(ref.path));
                choice.Items().Append(option);
            }
        } else {
            firmwareTip.IsOpen(false);
            fail(result.GetNamedString(L"error"));
            catalogError = true;
        }
        choice.IsEnabled(!options.empty());
        if (selected < 0 && !options.empty() && available(preferred)) selected = 0;
        choice.SelectedIndex(selected);
        updating = false;
        selection();
    }

    void bind(hstring const& directory, std::function<void()> onClosed) {
        auto panel = find<StackPanel>(root,L"SystemContent");
        root.SizeChanged([panel](auto&&,auto const& args) {
            panel.Width(std::min(760.0,double(args.NewSize().Width)));
        });
        auto weak = weak_from_this();
        storage.Text(directory);
        firmwareTip.Target(choice);
        firmwareTip.Title(tr(L"NoFirmware"));
        nameTip.Target(name);
        nameTip.Title(tr(L"NameRequired"));
        name.Loaded([](auto const& sender,auto&&) {
            sender.template as<TextBox>().Focus(FocusState::Programmatic);
        });
        name.TextChanging([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->nameTip.IsOpen(false); });
        name.KeyDown([weak](auto&&,auto const& args) {
            if (args.Key() != Windows::System::VirtualKey::Escape) return;
            if (auto self = weak.lock(); self && self->nameTip.IsOpen()) {
                self->nameTip.IsOpen(false);
                args.Handled(true);
            }
        });
        find<Button>(root,L"BrowseStorage").Click([weak](auto&&,auto&&) {
            if (auto self = weak.lock()) {
                try { browse(hwnd(self->window),self->storage); }
                catch (hresult_error const&) { self->fail(L"picker"); }
            }
        });
        choice.SelectionChanged([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->selection(); });
        submit.Click([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->start(); });
        find<Button>(root,L"Cancel").Click([weak](auto&&,auto&&) {
            if (auto self = weak.lock(); self && !self->busy) self->window.Close();
        });
        window.AppWindow().Closing([weak](auto&&,auto const& args) {
            if (auto self = weak.lock(); self && self->busy) args.Cancel(true);
        });
        window.Closed([weak,onClosed](auto&&,auto&&) {
            if (auto self = weak.lock()) {
                self->closed = true;
                onClosed();
            }
        });
        windowFrame(window,root,tr(L"CreateTitle"));
    }

    void working(bool value) {
        busy = value;
        for (auto key : {L"BrowseStorage",L"Cancel"}) find<Button>(root,key).IsEnabled(!value);
        name.IsEnabled(!value);
        storage.IsEnabled(!value);
        choice.IsEnabled(!value && !options.empty());
        find<ProgressRing>(root,L"Creating").IsActive(value);
        selection();
    }

    fire_and_forget start() {
        if (busy || !submit.IsEnabled() || choice.SelectedIndex() < 0 || !available(preferred)) co_return;
        if (std::ranges::all_of(name.Text(), [](wchar_t c) {
            return Windows::Data::Text::UnicodeCharacters::IsWhitespace(c);
        })) { fail(L"invalid_name"); co_return; }
        auto alive = shared_from_this();
        auto req = op(L"create");
        put(req,L"name",name.Text());
        put(req,L"storage",storage.Text());
        put(req,L"runtime",preferred.path);
        put(req,L"runtimeId",preferred.id);
        req.SetNamedValue(L"catalogOnly",JsonValue::CreateBooleanValue(true));
        ++generation;
        message.IsOpen(false);
        working(true);
        apartment_context ui;
        co_await resume_background();
        auto result = call(req);
        co_await ui;
        if (!result.GetNamedBoolean(L"ok")) {
            working(false);
            fail(result.GetNamedString(L"error"));
            refresh();
            co_return;
        }
        busy = false;
        complete(result);
        window.Close();
    }
};
}

std::shared_ptr<Creation> createWindow(Window const& launcher, hstring const& directory, RuntimeRef const& runtime,
    std::function<bool(RuntimeRef const&)> available,
    std::function<void(JsonObject const&)> complete, std::function<void()> closed) {
    auto form = std::make_shared<InstanceForm>();
    form->preferred = runtime;
    form->complete = std::move(complete);
    form->available = std::move(available);
    form->bind(directory,std::move(closed));
    centerWindow(form->window,launcher,560,414);
    return form;
}
}
