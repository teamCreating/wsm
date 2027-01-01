#include "Creation.h"
#include "Details.h"
#include "Download.h"
#include "Preflight.h"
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

namespace {
using namespace std::chrono_literals;
using winrt::Microsoft::UI::Dispatching::DispatcherQueue;

hstring modelLabel(JsonObject const& item) {
    auto model = item.GetNamedString(L"model",item.GetNamedString(L"board"));
    auto variant = item.GetNamedString(L"variant",L"");
    return variant.empty() ? model : format(L"ModelVariant",{model,variant});
}

// Preparing a system is the same operation with or without a new instance.
// The firmware page borrows the launcher window and never creates a Data volume.
struct CreateForm : Creation, FirmwarePage, std::enable_shared_from_this<CreateForm> {
    Window window{nullptr};
    std::function<void(JsonObject const&)> complete;
    std::function<void(RuntimeRef const&)> use;
    FrameworkElement root = view(L"Create");
    FrameworkElement fields = view(L"SystemFields");
    TextBox name = find<TextBox>(fields,L"Name"), storage = find<TextBox>(fields,L"Storage"), path = find<TextBox>(fields,L"Path");
    RadioButtons source = find<RadioButtons>(fields,L"Source");
    TeachingTip nameTip = find<TeachingTip>(fields,L"NameTip");
    ComboBox device = find<ComboBox>(fields,L"Device"), version = find<ComboBox>(fields,L"Version");
    Grid onlinePanel = find<Grid>(fields,L"OnlinePanel");
    Grid estimate = find<Grid>(fields,L"Estimate");
    InfoBar formError = find<InfoBar>(fields,L"FormError");
    Button retrySource = find<Button>(fields,L"RetrySource");
    Button retryLibrary = find<Button>(root,L"RetryLibrary");
    ContentDialog dialog{nullptr};
    bool dialogOpen{};
    uint64_t fetchGeneration{};
    RuntimeRef reuse, runtime;
    JsonArray devices, versions;
    Button submit = find<Button>(root,L"Create"), pause = find<Button>(root,L"Pause"), cancel = find<Button>(root,L"Cancel");
    InfoBar message = find<InfoBar>(root,L"Error");
    DispatcherTimer timer;
    std::atomic_bool paused{};
    bool busy{}, downloading{}, closing{};
    hstring stage, ipsw, defaultStorage;
    uint64_t since{}, done{}, total{}, generation{}, listGeneration{};
    enum Source { Online, Local, Prepared };
    int previous{-1};
    JsonObject release{nullptr}, pending{nullptr};

    void show(RuntimeRef const& prepared) override {
        if (!busy && !prepared.path.empty()) {
            // RadioButtons may defer its first SelectionChanged until Loaded.
            runtime = prepared;
            if (previous == Prepared) path.Text(runtime.path);
            source.SelectedIndex(Prepared);
            clearError();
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
        return use && previous == Prepared ? defaultStorage : storage.Text();
    }

    fire_and_forget loadSystems() {
        auto alive = shared_from_this();
        auto token = ++listGeneration;
        auto req = op(L"catalog");
        put(req,L"storage",defaultStorage);
        apartment_context ui;
        co_await resume_background();
        auto result = call(req);
        co_await ui;
        if (token != listGeneration || busy) co_return;
        auto add = find<Button>(root,L"AddFirmware");
        add.Visibility(Visibility::Visible);
        if (!result.GetNamedBoolean(L"ok")) {
            status(result.GetNamedString(L"error"));
            retryLibrary.Visibility(Visibility::Visible);
            co_return;
        }
        if (retryLibrary.Visibility() == Visibility::Visible) {
            retryLibrary.Visibility(Visibility::Collapsed);
            message.IsOpen(false);
        }
        auto list = find<ListView>(root,L"Runtimes");
        list.Items().Clear();
        auto entries = result.GetNamedArray(L"runtimes");
        bool empty = entries.Size() == 0;
        find<StackPanel>(root,L"Empty").Visibility(empty ? Visibility::Visible : Visibility::Collapsed);
        list.Visibility(empty ? Visibility::Collapsed : Visibility::Visible);
        Grid::SetRow(add,empty ? 3 : 0);
        Grid::SetColumn(add,empty ? 0 : 1);
        Grid::SetColumnSpan(add,empty ? 2 : 1);
        add.HorizontalAlignment(empty ? HorizontalAlignment::Center : HorizontalAlignment::Right);
        for (auto const& entry : entries) {
            auto system = entry.GetObject();
            auto entryRef = RuntimeRef::from(system);
            auto card = view(L"RuntimeCard");
            auto model = modelLabel(system);
            auto build = format(L"CurrentVersion",{system.GetNamedString(L"version"),system.GetNamedString(L"build")});
            Automation::AutomationProperties::SetName(card,format(L"FirmwareItemName",{model,build,entryRef.path}));
            find<TextBlock>(card,L"SystemName").Text(model);
            find<TextBlock>(card,L"SystemVersion").Text(build);
            find<TextBlock>(card,L"SystemPath").Text(entryRef.path);
            auto weak = weak_from_this();
            find<MenuFlyoutItem>(card,L"UseFirmware").Click([weak,entryRef](auto&&,auto&&) {
                if (auto self = weak.lock(); self && !self->busy) self->use(entryRef);
            });
            find<MenuFlyoutItem>(card,L"CheckFirmware").Click([weak,entryRef](auto&&,auto&&) {
                if (auto self = weak.lock(); self && !self->busy) self->start(entryRef);
            });
            list.Items().Append(card);
        }
    }

    void choose(TextBox const& field, bool file = false) {
        try { browse(hwnd(window),field,file); }
        catch (hresult_error const&) { fail(L"picker"); }
    }

    void bind(hstring const& directory, RuntimeRef const& prepared, std::function<void()> closed) {
        // Bound the centered column by the viewport even when every field is empty.
        auto panel = find<StackPanel>(root,L"SystemContent");
        root.SizeChanged([panel](auto&&,auto const& args) {
            panel.Width(std::min(760.0,double(args.NewSize().Width)));
        });
        auto weak = weak_from_this();
        if (use) {
            root.as<Grid>().Background(nullptr);
            find<Grid>(root,L"FirmwareHeader").Visibility(Visibility::Visible);
            find<ScrollViewer>(root,L"SystemScroll").Visibility(Visibility::Collapsed);
            auto footer = find<StackPanel>(root,L"ActionBar");
            footer.Background(nullptr);
            footer.Padding(ThicknessHelper::FromLengths(24,0,24,16));
            name.Visibility(Visibility::Collapsed);
            find<FrameworkElement>(fields,L"Divider").Visibility(Visibility::Collapsed);
            storage.Header(box_value(tr(L"FirmwareStorage")));
            cancel.Visibility(Visibility::Collapsed);
            submit.Visibility(Visibility::Collapsed);
            auto add = find<Button>(root,L"AddFirmware");
            auto label = find<TextBlock>(root,L"AddLabel");
            Automation::AutomationProperties::SetLabeledBy(add,label);
            add.Click([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->addFirmware(); });
            retryLibrary.Click([weak](auto&&,auto&&) {
                if (auto self = weak.lock()) self->loadSystems();
            });
            dialog = ContentDialog();
            dialog.Title(box_value(label.Text()));
            dialog.DefaultButton(ContentDialogButton::Primary);
            dialog.Content(fields);
            dialog.CloseButtonText(tr(L"CancelButton"));
            dialog.PrimaryButtonClick([weak](auto&&,auto const& args) {
                if (auto self = weak.lock()) {
                    self->start();
                    args.Cancel(!self->busy);
                }
            });
            root.SizeChanged([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->resizeForm(); });
        } else {
            find<ContentPresenter>(root,L"FieldsHost").Content(fields);
            nameTip.Target(name);
            nameTip.Title(tr(L"NameRequired"));
            // Keep keyboard focus on the field while showing validation.
            name.TextChanging([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->nameTip.IsOpen(false); });
            name.KeyDown([weak](auto&&,auto const& args) {
                if (args.Key() != Windows::System::VirtualKey::Escape) return;
                if (auto self = weak.lock(); self && self->nameTip.IsOpen()) {
                    self->nameTip.IsOpen(false);
                    args.Handled(true);
                }
            });
            windowFrame(window,root,tr(L"CreateTitle"));
        }
        defaultStorage = directory;
        storage.Text(directory);
        runtime = prepared;
        if (!use) {
            window.AppWindow().Closing([weak](auto&&,auto const& args) {
                if (auto self = weak.lock(); self && !self->canClose()) args.Cancel(true);
            });
        }
        window.Closed([weak,closed = std::move(closed)](auto&&,auto&&) {
            if (auto self = weak.lock()) {
                ++self->generation;
                ++self->listGeneration;
                ++self->fetchGeneration;
                self->timer.Stop();
                if (closed) closed();
            }
        });
        cancel.Click([weak](auto&&,auto&&) {
            if (auto self = weak.lock(); self && !self->busy && !self->use) self->window.Close();
        });
        find<Button>(fields,L"BrowseStorage").Click([this](auto&&,auto&&) { choose(storage); });
        find<Button>(fields,L"BrowseSource").Click([this](auto&&,auto&&) { choose(path,previous == Local); });
        fields.SizeChanged([weak](auto&&,auto const& args) {
            if (auto self = weak.lock()) {
                // RadioButtons fills columns top to bottom. Never let three
                // choices wrap into two columns in the wrong reading order.
                auto width = args.NewSize().Width;
                self->source.MaxColumns(width < 356 ? 1 : 3);
                auto first = GridLengthHelper::FromValueAndType(width < 324 ? 2 : 3, GridUnitType::Star);
                for (auto grid : {self->onlinePanel,self->estimate})
                    grid.ColumnDefinitions().GetAt(0).Width(first);
            }
        });
        source.Loaded([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->updateSource(); });
        source.SelectionChanged([this](auto&&,auto&&) { if (source.IsLoaded()) updateSource(); });
        storage.TextChanged([this](auto&&,auto&&) {
            if (previous == Online && !busy) inspectSource(true);
        });
        path.TextChanged([this](auto&&,auto&&) {
            if (previous == Local && !busy) inspectSource();
            if (previous == Prepared && !busy) {
                clearError();
                updateAction();
            }
        });
        device.SelectionChanged([this](auto&&,auto&&) {
            if (previous == Online && !busy && device.SelectedIndex() >= 0) fetchOnline();
        });
        version.SelectionChanged([this](auto&&,auto&&) {
            if (previous == Online && !busy && version.SelectedIndex() >= 0) inspectSource();
        });
        retrySource.Click([this](auto&&,auto&&) { loadSource(); });
        submit.Click([this](auto&&,auto&&) {
            if (use && pending) run(pending,false);
            else if (!use) start();
        });
        pause.Click([this](auto&&,auto&&) { paused = true; pause.IsEnabled(false); });
        timer.Interval(1s);
        timer.Tick([this](auto&&,auto&&) { renderProgress(); });
    }

    bool canClose() override {
        if (!busy) { if (dialogOpen) dialog.Hide(); return true; }
        if (downloading) { closing = true; paused = true; }
        message.Severity(InfoBarSeverity::Informational);
        message.Message(tr(downloading ? L"Pausing" : L"StopDuringInstall"));
        message.IsOpen(true);
        return false;
    }

    // The source fields have a single owner: the creation window, or a
    // ContentDialog inside the main window. Long transfers run on the page.
    fire_and_forget addFirmware() {
        if (dialogOpen || busy || !root.XamlRoot()) co_return;
        auto alive = shared_from_this();
        dialogOpen = true;
        dialog.XamlRoot(root.XamlRoot());
        formError.IsOpen(false);
        resizeForm();
        loadSource();
        try { co_await dialog.ShowAsync(); }
        catch (hresult_error const&) { if (root.XamlRoot()) status(L"library_error"); }
        dialogOpen = false;
        ++generation;
        ++fetchGeneration;
    }

    void resizeForm() {
        if (!dialogOpen || !root.XamlRoot()) return;
        fields.Width(std::clamp(double(root.XamlRoot().Size().Width) - 104.0, 180.0, 432.0));
    }

    void setAction(hstring const& text) {
        if (use) dialog.PrimaryButtonText(text);
        else submit.Content(box_value(text));
    }

    void enableAction(bool enabled) {
        if (use) dialog.IsPrimaryButtonEnabled(enabled);
        else submit.IsEnabled(enabled);
    }

    void updateAction() {
        if (!use) setAction(tr(L"CreateButton"));
        else if (previous == Prepared) setAction(tr(L"LinkFirmware"));
        else if (previous == Local) setAction(tr(L"PrepareLocal"));
        else setAction(tr(reuse.path.empty() ? L"PrepareDownload" : L"VerifyFirmware"));
    }

    void status(hstring const& code) {
        retryLibrary.Visibility(Visibility::Collapsed);
        message.Severity(code == L"download_paused" ? InfoBarSeverity::Informational : InfoBarSeverity::Error);
        message.Message(error(code));
        message.IsOpen(true);
    }

    void fail(hstring const& code) {
        if (!use && code == L"invalid_name") {
            message.IsOpen(false);
            name.Focus(FocusState::Programmatic);
            nameTip.IsOpen(true);
            return;
        }
        if (use && dialogOpen && !busy) {
            retrySource.Visibility(Visibility::Collapsed);
            formError.Message(error(code));
            formError.IsOpen(true);
        } else status(code);
        if (use && !dialogOpen) return;
        if (code == L"invalid_storage") storage.Focus(FocusState::Programmatic);
        if (code == L"invalid_runtime" || code == L"invalid_ipsw") path.Focus(FocusState::Programmatic);
    }

    void clearError() {
        formError.IsOpen(false);
        if (!use) message.IsOpen(false);
    }

    void resetSelection() {
        ++generation;
        release = nullptr;
        reuse = {};
        estimate.Visibility(Visibility::Collapsed);
        clearError();
        enableAction(previous == Prepared);
        updateAction();
    }

    RuntimeRef preparedSelection() const {
        auto text = path.Text();
        return text == runtime.path ? runtime : RuntimeRef{text,{}};
    }

    void updateSource() {
        int index = source.SelectedIndex();
        if (index < 0 || index == previous) return;
        if (previous == Prepared) runtime = preparedSelection();
        if (previous == Local) ipsw = path.Text();
        previous = index;
        ++fetchGeneration;
        resetSelection();
        if (use) find<Grid>(fields,L"StorageRow").Visibility(index != Prepared ? Visibility::Visible : Visibility::Collapsed);
        path.Header(box_value(tr(index == Prepared ? L"RuntimeFolder" : L"FilePath")));
        auto nextPath = index == Prepared ? runtime.path : ipsw;
        bool pathChanged = path.Text() != nextPath;
        path.Text(nextPath);
        find<Grid>(fields,L"PathRow").Visibility(index == Online ? Visibility::Collapsed : Visibility::Visible);
        onlinePanel.Visibility(index == Online ? Visibility::Visible : Visibility::Collapsed);
        // TextChanged already inspects a restored local file.
        if (index != Local || !pathChanged) loadSource();
    }

    void loadSource() {
        if (busy || (use && !dialogOpen) || previous < 0 || previous == Prepared) return;
        if (previous == Online && (!devices.Size() || (device.SelectedIndex() >= 0 && !versions.Size()))) {
            fetchOnline();
        } else {
            inspectSource();
        }
    }

    void sourceFailure(hstring const& code) {
        bool editPath = code == L"invalid_ipsw" || code == L"invalid_storage";
        retrySource.Visibility(editPath ? Visibility::Collapsed : Visibility::Visible);
        formError.Message(error(code));
        formError.IsOpen(true);
    }

    fire_and_forget fetchOnline() {
        auto alive = shared_from_this();
        auto token = ++fetchGeneration;
        resetSelection();
        versions = JsonArray();
        version.Items().Clear();
        version.IsEnabled(false);
        auto index = device.SelectedIndex();
        auto indicator = find<ProgressBar>(fields,L"OnlineLoading");
        Grid::SetColumn(indicator,index < 0 ? 0 : 1);
        indicator.Visibility(Visibility::Visible);
        auto req = op(L"online");
        if (index >= 0) put(req,L"device",devices.GetObjectAt(index).GetNamedString(L"device"));
        apartment_context ui;
        co_await resume_background();
        auto result = call(req);
        co_await ui;
        if (token != fetchGeneration || busy) co_return;
        indicator.Visibility(Visibility::Collapsed);
        if (!result.GetNamedBoolean(L"ok")) { sourceFailure(result.GetNamedString(L"error")); co_return; }
        if (index < 0) {
            devices = result.GetNamedArray(L"items");
            for (auto const& item : devices) {
                device.Items().Append(box_value(modelLabel(item.GetObject())));
            }
            device.IsEnabled(true);
        } else {
            versions = result.GetNamedArray(L"items");
            for (auto const& item : versions) {
                auto row = item.GetObject();
                version.Items().Append(box_value(format(L"ReleaseVersion",{
                    row.GetNamedString(L"version"),row.GetNamedString(L"build")})));
            }
            version.IsEnabled(true);
        }
    }

    fire_and_forget inspectSource(bool editingStorage = false) {
        auto alive = shared_from_this();
        if (busy || (use && !dialogOpen) || previous < 0 || previous == Prepared) co_return;
        bool online = previous == Online;
        if (online && version.SelectedIndex() < 0) co_return;
        resetSelection();
        auto token = generation;
        auto req = op(online ? L"catalog" : L"inspect");
        if (online) {
            put(req,L"storage",storage.Text());
        } else {
            if (path.Text().empty()) co_return;
            put(req,L"ipsw",path.Text());
        }
        apartment_context ui;
        if (!online || editingStorage) {
            co_await resume_after(350ms);
            co_await ui;
            if (token != generation || busy) co_return;
        }
        co_await resume_background();
        auto info = call(req);
        co_await ui;
        if (token != generation || busy) co_return;
        if (!info.GetNamedBoolean(L"ok")) { sourceFailure(info.GetNamedString(L"error")); co_return; }
        release = online ? versions.GetObjectAt(version.SelectedIndex()) : info;
        if (online) {
            for (auto const& item : info.GetNamedArray(L"runtimes")) {
                auto r = item.GetObject();
                if (r.GetNamedString(L"board") == release.GetNamedString(L"board") &&
                    r.GetNamedString(L"version") == release.GetNamedString(L"version") &&
                    r.GetNamedString(L"build") == release.GetNamedString(L"build")) {
                    reuse = RuntimeRef::from(r);
                    break;
                }
            }
        }
        auto size = online ? uint64_t(release.GetNamedNumber(L"size")) : 0;
        auto summary = find<TextBlock>(fields,L"SourceSize");
        if (!reuse.path.empty()) summary.Text(tr(L"Reusing"));
        else if (online) summary.Text(format(L"DownloadSize",{gibibytes(size)}));
        else summary.Text(format(L"CurrentVersion",{release.GetNamedString(L"version"),release.GetNamedString(L"build")}));
        auto space = find<TextBlock>(fields,L"Space");
        space.Visibility(reuse.path.empty() ? Visibility::Visible : Visibility::Collapsed);
        if (reuse.path.empty()) space.Text(format(L"RequiredSpace",{gibibytes(size + wsm::prepareSpace)}));
        estimate.Visibility(Visibility::Visible);
        updateAction();
        enableAction(true);
    }

    void report(hstring const& next, uint64_t n = 0, uint64_t all = 0) {
        if (stage != next) since = GetTickCount64();
        stage = next;
        done = n;
        total = all;
        renderProgress();
    }

    void renderProgress() {
        find<TextBlock>(root,L"Stage").Text(tr(L"Stage_" + stage));
        auto bar = find<ProgressBar>(root,L"Bar");
        bar.IsIndeterminate(!total);
        if (total) bar.Value(100.0 * done / total);
        find<TextBlock>(root,L"StageValue").Text(total
            ? format(L"StageAmount",{gibibytes(done), gibibytes(total)})
            : format(L"StageElapsed",{to_hstring((GetTickCount64()-since)/1000)}));
    }

    void working(bool value) {
        busy = value;
        fields.IsHitTestVisible(!value);
        if (use) {
            find<Button>(root,L"AddFirmware").IsEnabled(!value);
            find<ListView>(root,L"Runtimes").IsEnabled(!value);
            submit.Visibility(!value && pending ? Visibility::Visible : Visibility::Collapsed);
        }
        device.IsEnabled(!value && devices.Size());
        version.IsEnabled(!value && versions.Size());
        for (auto const& box : {name,storage,path}) box.IsEnabled(!value);
        source.IsEnabled(!value);
        for (auto key : {L"BrowseSource",L"BrowseStorage"}) find<Button>(fields,key).IsEnabled(!value);
        submit.IsEnabled(!value);
        cancel.IsEnabled(!value);
        cancel.Visibility(use || (value && downloading) ? Visibility::Collapsed : Visibility::Visible);
        find<StackPanel>(root,L"Progress").Visibility(value ? Visibility::Visible : Visibility::Collapsed);
        if (value) timer.Start(); else timer.Stop();
        pause.IsEnabled(value);
        pause.Visibility(value && downloading ? Visibility::Visible : Visibility::Collapsed);
    }

    void start(RuntimeRef const& check = {}) {
        if (busy) return;
        const bool checking = !check.path.empty();
        auto index = checking ? Prepared : previous;
        if (!use && std::ranges::all_of(name.Text(), [](wchar_t c) {
            return Windows::Data::Text::UnicodeCharacters::IsWhitespace(c);
        })) {
            fail(L"invalid_name"); return;
        }
        if (index != Prepared && !release) { inspectSource(); return; }
        if (index != Online && !checking && path.Text().empty()) { fail(index == Local ? L"invalid_ipsw" : L"invalid_runtime"); return; }
        auto req = op(use ? L"prepareFirmware" : L"create");
        if (!use) put(req,L"name",name.Text());
        put(req,L"storage",checking ? defaultStorage : destination());
        req.SetNamedValue(L"progress",JsonValue::CreateBooleanValue(true));
        if (index == Local || (index == Online && reuse.path.empty())) {
            req.SetNamedValue(L"release",release);
            if (index == Local) put(req,L"ipsw",path.Text());
        } else {
            auto selected = checking ? check : index == Online ? reuse : preparedSelection();
            put(req,L"runtime",selected.path);
            if (!selected.id.empty()) put(req,L"runtimeId",selected.id);
        }
        run(req,checking);
    }

    // A firmware transfer outlives the dialog. Resume the submitted request
    // even if the user opened and dismissed a different draft in the meantime.
    fire_and_forget run(JsonObject req, bool checking) {
        if (busy) co_return;
        auto alive = shared_from_this();
        const bool needsDownload = req.HasKey(L"release") && !req.HasKey(L"ipsw");
        if (!checking) pending = nullptr;
        downloading = needsDownload;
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
                auto info = req.GetNamedObject(L"release");
                auto dir = req.GetNamedString(L"storage");
                wsm::preflight(true);
                auto preferences = call(op(L"list"));
                if (!preferences.GetNamedBoolean(L"ok")) throw std::runtime_error("library_error");
                auto threads = unsigned(preferences.GetNamedNumber(L"downloadThreads"));
                auto file = wsm::download(std::wstring{info.GetNamedString(L"url")}, std::wstring{info.GetNamedString(L"sha256")},
                    uint64_t(info.GetNamedNumber(L"size")), std::wstring{dir}, paused, [queue,alive](uint64_t n,uint64_t all) {
                        queue.TryEnqueue([alive,n,all] {
                            if (n == all) alive->report(L"hash");
                            else alive->report(L"download",n,all);
                        });
                    },threads);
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
            if (use) status(failure); else fail(failure);
            if (!checking) {
                if (use) pending = req;
                submit.Content(box_value(tr(failure == L"download_paused" ? L"ResumeButton" : L"RetryCreate")));
                submit.Visibility(Visibility::Visible);
            } else loadSystems();
            co_return;
        }
        if (use) {
            if (!checking) {
                path.Text(L"");
                runtime = {};
                ipsw.clear();
                source.SelectedIndex(Online);
                storage.Text(defaultStorage);
                version.SelectedIndex(-1);
                resetSelection();
            } else {
                message.Severity(InfoBarSeverity::Success);
                message.Message(format(L"FirmwareReady",{result.GetNamedString(L"version"),result.GetNamedString(L"build")}));
                message.IsOpen(true);
            }
            loadSystems();
            co_return;
        }
        complete(result);
        window.Close();
    }
};
}

std::shared_ptr<Creation> createWindow(Window const& launcher, hstring const& directory, RuntimeRef const& runtime,
    std::function<void(JsonObject const&)> complete, std::function<void()> closed) {
    auto form = std::make_shared<CreateForm>();
    form->window = Window();
    form->complete = std::move(complete);
    form->bind(directory,runtime,std::move(closed));
    centerWindow(form->window, launcher, 620, 520);
    return form;
}

std::shared_ptr<FirmwarePage> firmwarePage(Window const& owner, hstring const& storage,
                                          std::function<void(RuntimeRef const&)> use) {
    auto page = std::make_shared<CreateForm>();
    page->window = owner;
    page->use = std::move(use);
    page->bind(storage,{},{});
    return page;
}
}
