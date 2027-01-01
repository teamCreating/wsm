#include "Creation.h"
#include "Details.h"
#include "Download.h"
#include "Preflight.h"
#include <shobjidl.h>
#include <algorithm>
#include <winrt/Microsoft.UI.Xaml.Controls.Primitives.h>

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

namespace {
using namespace std::chrono_literals;
using winrt::Microsoft::UI::Dispatching::DispatcherQueue;

// Preparing a system is the same operation with or without a new instance.
// The firmware page borrows the launcher window and never creates a Data volume.
struct CreateForm : Creation, FirmwarePage, std::enable_shared_from_this<CreateForm> {
    Window window{nullptr};
    std::function<void(JsonObject const&)> complete;
    std::function<void(hstring const&)> use;
    FrameworkElement root = view(L"Create");
    TextBox name = find<TextBox>(root,L"Name"), storage = find<TextBox>(root,L"Storage"), path = find<TextBox>(root,L"Path");
    ComboBox source = find<ComboBox>(root,L"Source");
    CheckBox network = find<CheckBox>(root,L"Network");
    Button submit = find<Button>(root,L"Create"), pause = find<Button>(root,L"Pause"), cancel = find<Button>(root,L"Cancel");
    InfoBar message = find<InfoBar>(root,L"Error");
    DispatcherTimer timer;
    std::atomic_bool paused{};
    bool busy{}, downloading{}, closing{};
    hstring stage, runtime, ipsw, defaultStorage;
    uint64_t since{}, done{}, total{}, generation{}, listGeneration{};
    int previous{};
    JsonObject catalog{nullptr};

    void show(hstring const& prepared) override {
        if (!busy && !prepared.empty()) {
            source.SelectedIndex(0);
            path.Text(prepared);
            message.IsOpen(false);
        }
        activate(window);
    }

    FrameworkElement content() const override { return root; }

    void refresh(hstring const& directory) override {
        if (busy) return;
        if (storage.Text() == defaultStorage) storage.Text(directory);
        defaultStorage = directory;
        loadSystems();
    }

    hstring destination() const {
        // Linking an existing system never relocates its files.
        return use && source.SelectedIndex() == 0 ? defaultStorage : storage.Text();
    }

    fire_and_forget loadSystems() {
        auto alive = shared_from_this();
        auto token = ++listGeneration;
        auto req = op(L"catalog");
        put(req,L"storage",destination());
        apartment_context ui;
        co_await resume_background();
        auto result = call(req);
        co_await ui;
        if (token != listGeneration || busy) co_return;
        if (!result.GetNamedBoolean(L"ok")) { fail(result.GetNamedString(L"error")); co_return; }
        auto list = find<StackPanel>(root,L"Runtimes");
        list.Children().Clear();
        auto entries = result.GetNamedArray(L"runtimes");
        find<TextBlock>(root,L"Empty").Visibility(entries.Size() ? Visibility::Collapsed : Visibility::Visible);
        for (auto const& entry : entries) {
            auto system = entry.GetObject();
            auto directory = system.GetNamedString(L"runtime");
            auto card = view(L"RuntimeCard");
            find<TextBlock>(card,L"SystemName").Text(format(L"CurrentVersion",{
                system.GetNamedString(L"version"),system.GetNamedString(L"build")}));
            find<TextBlock>(card,L"SystemPath").Text(directory);
            auto weak = weak_from_this();
            find<Button>(card,L"UseFirmware").Click([weak,directory](auto&&,auto&&) {
                if (auto self = weak.lock()) self->use(directory);
            });
            find<Button>(card,L"CheckFirmware").Click([weak,directory](auto&&,auto&&) {
                if (auto self = weak.lock(); self && !self->busy) self->start(directory);
            });
            list.Children().Append(card);
        }
    }

    void choose(TextBox const& field, bool file = false) {
        try { browse(hwnd(window),field,file); }
        catch (hresult_error const&) { fail(L"picker"); }
    }

    void bind(hstring const& directory, hstring const& prepared, std::function<void()> closed) {
        // Bound the centered column by the viewport even when every field is empty.
        auto panel = find<StackPanel>(root,L"SystemContent");
        root.SizeChanged([panel](auto&&,auto const& args) {
            panel.Width(std::min(760.0,double(args.NewSize().Width)));
        });
        if (use) {
            root.as<Grid>().Background(nullptr);
            find<StackPanel>(root,L"FirmwareHeader").Visibility(Visibility::Visible);
            name.Visibility(Visibility::Collapsed);
            find<FrameworkElement>(root,L"Divider").Visibility(Visibility::Collapsed);
            storage.Header(box_value(tr(L"FirmwareStorage")));
            cancel.Visibility(Visibility::Collapsed);
        } else {
            windowFrame(window,root,tr(L"CreateTitle"));
        }
        defaultStorage = directory;
        storage.Text(directory);
        path.Text(prepared);
        auto weak = weak_from_this();
        if (!use) {
            window.AppWindow().Closing([weak](auto&&,auto const& args) {
                if (auto self = weak.lock(); self && !self->canClose()) args.Cancel(true);
            });
        }
        window.Closed([weak,closed = std::move(closed)](auto&&,auto&&) {
            if (auto self = weak.lock()) {
                // Discard pending catalog/inspection results even if a new window opens.
                ++self->generation;
                ++self->listGeneration;
                self->timer.Stop();
                if (closed) closed();
            }
        });
        cancel.Click([weak](auto&&,auto&&) {
            if (auto self = weak.lock(); self && !self->busy) self->window.Close();
        });
        find<Button>(root,L"BrowseStorage").Click([this](auto&&,auto&&) { choose(storage); });
        find<Button>(root,L"BrowseSource").Click([this](auto&&,auto&&) { choose(path,source.SelectedIndex() == 1); });
        source.SelectionChanged([this](auto&&,auto&&) { updateSource(); });
        storage.TextChanged([this](auto&&,auto&&) {
            if (source.SelectedIndex() == 2 && !busy) inspectSource();
        });
        path.TextChanged([this](auto&&,auto&&) {
            if (source.SelectedIndex() == 1 && !busy) inspectSource();
        });
        submit.Click([this](auto&&,auto&&) { start(); });
        pause.Click([this](auto&&,auto&&) { paused = true; pause.IsEnabled(false); });
        timer.Interval(1s);
        timer.Tick([this](auto&&,auto&&) { renderProgress(); });
        updateSource();
    }

    bool canClose() override {
        if (!busy) return true;
        if (downloading) { closing = true; paused = true; }
        message.Severity(InfoBarSeverity::Informational);
        message.Message(tr(downloading ? L"Pausing" : L"StopDuringInstall"));
        message.IsOpen(true);
        return false;
    }

    void updateAction() {
        if (!use) submit.Content(box_value(tr(L"CreateButton")));
        else if (previous == 0) submit.Content(box_value(tr(L"LinkFirmware")));
        else if (previous == 1) submit.Content(box_value(tr(L"PrepareLocal")));
        else submit.Content(box_value(tr(catalog && !catalog.GetNamedString(L"runtime").empty() ?
            L"VerifyFirmware" : L"PrepareDownload")));
    }

    void updateSource() {
        if (previous == 0) runtime = path.Text();
        if (previous == 1) ipsw = path.Text();
        previous = source.SelectedIndex();
        auto online = previous == 2;
        catalog = nullptr;
        if (use) find<Grid>(root,L"StorageRow").Visibility(previous ? Visibility::Visible : Visibility::Collapsed);
        path.Text(previous == 0 ? runtime : ipsw);
        path.Header(box_value(tr(previous == 0 ? L"RuntimeFolder" : L"FilePath")));
        network.Visibility(previous ? Visibility::Visible : Visibility::Collapsed);
        find<Grid>(root,L"PathRow").Visibility(online ? Visibility::Collapsed : Visibility::Visible);
        auto estimate = find<TextBlock>(root,L"Estimate");
        estimate.Visibility(previous ? Visibility::Visible : Visibility::Collapsed);
        estimate.Text(previous == 1 ? tr(L"LocalSize") : hstring{});
        message.IsOpen(false);
        submit.IsEnabled(!online);
        updateAction();
        ++generation;
        if (previous != 0) inspectSource();
    }

    fire_and_forget inspectSource() {
        auto alive = shared_from_this();
        if (busy) co_return;
        auto token = ++generation;
        bool online = source.SelectedIndex() == 2;
        auto estimate = find<TextBlock>(root,L"Estimate");
        catalog = nullptr;
        submit.IsEnabled(false);
        message.IsOpen(false);
        estimate.Text(online ? hstring{} : tr(L"LocalSize"));
        if (!online && path.Text().empty()) co_return;
        auto req = op(online ? L"catalog" : L"inspect");
        if (online) put(req,L"storage",storage.Text());
        else put(req,L"ipsw",path.Text());
        apartment_context ui;
        co_await resume_after(350ms);
        co_await ui;
        if (token != generation || busy) co_return;
        co_await resume_background();
        auto info = call(req);
        co_await ui;
        if (token != generation || busy) co_return;
        if (!info.GetNamedBoolean(L"ok")) { fail(info.GetNamedString(L"error")); co_return; }
        if (!online) {
            if (!info.GetNamedBoolean(L"known")) { fail(L"unverified_source"); co_return; }
            estimate.Text(format(L"ImportSize",{info.GetNamedString(L"version"),info.GetNamedString(L"build"),
                gibibytes(uint64_t(info.GetNamedNumber(L"size")))}));
            submit.IsEnabled(true);
            co_return;
        }
        catalog = info;
        updateAction();
        auto reusable = !info.GetNamedString(L"runtime").empty();
        find<TextBlock>(root,L"Estimate").Text(reusable
            ? format(L"Reusing",{info.GetNamedString(L"version"), info.GetNamedString(L"build")})
            : format(L"OnlineSize",{gibibytes(uint64_t(info.GetNamedNumber(L"size")))}));
        network.Visibility(reusable ? Visibility::Collapsed : Visibility::Visible);
        submit.IsEnabled(true);
    }

    void fail(hstring const& code) {
        message.Severity(code == L"download_paused" ? InfoBarSeverity::Informational : InfoBarSeverity::Error);
        message.Message(error(code));
        message.IsOpen(true);
        if (code == L"invalid_name") name.Focus(FocusState::Programmatic);
        if (code == L"invalid_storage") storage.Focus(FocusState::Programmatic);
        if (code == L"invalid_runtime" || code == L"invalid_ipsw") path.Focus(FocusState::Programmatic);
    }

    void report(hstring const& next, uint64_t n = 0, uint64_t all = 0) {
        if (stage != next) since = GetTickCount64();
        stage = next;
        done = n;
        total = all;
        renderProgress();
    }

    void renderProgress() {
        auto label = tr(L"Stage_" + stage);
        auto bar = find<ProgressBar>(root,L"Bar");
        bar.IsIndeterminate(!total);
        if (total) bar.Value(100.0 * done / total);
        find<TextBlock>(root,L"Stage").Text(total
            ? format(L"StageAmount",{label, gibibytes(done), gibibytes(total)})
            : format(L"StageElapsed",{label, to_hstring((GetTickCount64()-since)/1000)}));
    }

    void working(bool value) {
        busy = value;
        find<StackPanel>(root,L"Fields").IsHitTestVisible(!value);
        for (auto const& box : {name,storage,path}) box.IsEnabled(!value);
        source.IsEnabled(!value);
        network.IsEnabled(!value);
        for (auto key : {L"BrowseSource",L"BrowseStorage"}) find<Button>(root,key).IsEnabled(!value);
        submit.IsEnabled(!value);
        cancel.IsEnabled(!value);
        cancel.Visibility(use || (value && downloading) ? Visibility::Collapsed : Visibility::Visible);
        find<StackPanel>(root,L"Progress").Visibility(value ? Visibility::Visible : Visibility::Collapsed);
        if (value) timer.Start(); else timer.Stop();
        pause.IsEnabled(value);
        pause.Visibility(value && downloading ? Visibility::Visible : Visibility::Collapsed);
    }

    fire_and_forget start(hstring check = {}) {
        if (busy) co_return;
        auto alive = shared_from_this();
        auto index = check.empty() ? source.SelectedIndex() : 0;
        if (!use && std::wstring_view(name.Text()).find_first_not_of(L" \t\r\n") == std::wstring_view::npos) {
            fail(L"invalid_name"); co_return;
        }
        if (index == 2 && !catalog) { inspectSource(); co_return; }
        if (index != 2 && check.empty() && path.Text().empty()) { fail(index ? L"invalid_ipsw" : L"invalid_runtime"); co_return; }
        auto req = op(use ? L"prepareFirmware" : L"create");
        if (!use) put(req,L"name",name.Text());
        auto dir = destination();
        put(req,L"storage",dir);
        req.SetNamedValue(L"allowNetwork",JsonValue::CreateBooleanValue(index != 0 && network.IsChecked().Value()));
        req.SetNamedValue(L"progress",JsonValue::CreateBooleanValue(true));
        auto info = catalog;
        const bool needsDownload = index == 2 && info.GetNamedString(L"runtime").empty();
        downloading = needsDownload;
        if (!check.empty()) put(req,L"runtime",check);
        else if (!needsDownload) put(req,index == 1 ? L"ipsw" : L"runtime",index == 2 ? info.GetNamedString(L"runtime") : path.Text());
        paused = false;
        message.IsOpen(false);
        working(true);
        report(L"probe");
        auto queue = DispatcherQueue::GetForCurrentThread();
        apartment_context ui;
        co_await resume_background();
        JsonObject result{nullptr};
        hstring failure;
        try {
            if (needsDownload) {
                wsm::preflight(true);
                auto file = wsm::download(std::wstring{info.GetNamedString(L"url")}, std::wstring{info.GetNamedString(L"sha256")},
                    uint64_t(info.GetNamedNumber(L"size")), std::wstring{dir}, paused, [queue,alive](uint64_t n,uint64_t all) {
                        queue.TryEnqueue([alive,n,all] {
                            if (n == all) alive->report(L"hash");
                            else alive->report(L"download",n,all);
                        });
                    });
                put(req,L"ipsw",hstring{file});
                co_await ui;
                downloading = false;
                pause.Visibility(Visibility::Collapsed);
                if (!use) cancel.Visibility(Visibility::Visible);
                co_await resume_background();
                if (paused) throw std::runtime_error("download_paused");
            }
            result = call(req,[queue,alive](std::string const& line) {
                auto event = JsonObject::Parse(to_hstring(line));
                auto phase = event.GetNamedString(L"stage");
                auto n = uint64_t(event.GetNamedNumber(L"done",0.0));
                auto total = uint64_t(event.GetNamedNumber(L"total",0.0));
                queue.TryEnqueue([alive,phase,n,total] { alive->report(phase,n,total); });
            });
            if (!result.GetNamedBoolean(L"ok")) failure = result.GetNamedString(L"error");
        } catch (std::runtime_error const& e) { failure = to_hstring(e.what()); }
          catch (...) { failure = L"install_failed"; }
        co_await ui;
        downloading = false;
        working(false);
        if (closing) {
            window.Close();
            co_return;
        }
        if (!failure.empty()) {
            fail(failure);
            if (check.empty()) submit.Content(box_value(tr(failure == L"download_paused" ? L"ResumeButton" : L"RetryCreate")));
            else loadSystems();
            co_return;
        }
        if (use) {
            if (check.empty() && index == 0) path.Text(L"");
            if (source.SelectedIndex() == 2) inspectSource();
            updateAction();
            message.Severity(InfoBarSeverity::Success);
            message.Message(format(L"FirmwareReady",{result.GetNamedString(L"version"),result.GetNamedString(L"build")}));
            message.IsOpen(true);
            loadSystems();
            co_return;
        }
        complete(result);
        window.Close();
    }
};
}

std::shared_ptr<Creation> createWindow(Window const& launcher, hstring const& directory, hstring const& runtime,
    std::function<void(JsonObject const&)> complete, std::function<void()> closed) {
    auto form = std::make_shared<CreateForm>();
    form->window = Window();
    form->complete = std::move(complete);
    form->bind(directory,runtime,std::move(closed));
    centerWindow(form->window, launcher, 620, 560);
    return form;
}

std::shared_ptr<FirmwarePage> firmwarePage(Window const& owner, hstring const& storage,
                                          std::function<void(hstring const&)> use) {
    auto page = std::make_shared<CreateForm>();
    page->window = owner;
    page->use = std::move(use);
    page->bind(storage,{},{});
    return page;
}
}
