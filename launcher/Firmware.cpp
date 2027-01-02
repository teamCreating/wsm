#include "Creation.h"
#include "Details.h"
#include "Download.h"
#include "Preflight.h"
#include <algorithm>
#include <filesystem>
#include <vector>
#include <winrt/Microsoft.UI.Xaml.Automation.h>
#include <winrt/Microsoft.UI.Xaml.Controls.Primitives.h>

namespace ui {
namespace {
using namespace std::chrono_literals;
using Automation::AutomationProperties;
using winrt::Microsoft::UI::Dispatching::DispatcherQueue;

void visible(UIElement const& element, bool show) {
    element.Visibility(show ? Visibility::Visible : Visibility::Collapsed);
}

struct Addition {
    JsonObject request = op(L"prepareFirmware");
    hstring label, version, path;
};

// The dialog only describes the source. No download, inspection or verification
// is tied to the dialog lifetime.
struct AddForm : std::enable_shared_from_this<AddForm> {
    Window window{nullptr};
    ContentDialog dialog;
    FrameworkElement fields = view(L"SystemFields");
    TextBox storage = find<TextBox>(fields,L"Storage"), path = find<TextBox>(fields,L"Path");
    RadioButtons source = find<RadioButtons>(fields,L"Source");
    ComboBox device = find<ComboBox>(fields,L"Device"), version = find<ComboBox>(fields,L"Version");
    Grid onlinePanel = find<Grid>(fields,L"OnlinePanel"), estimate = find<Grid>(fields,L"Estimate");
    InfoBar formError = find<InfoBar>(fields,L"FormError");
    Button retry = find<Button>(fields,L"RetrySource");
    ProgressBar loading = find<ProgressBar>(fields,L"OnlineLoading");
    JsonArray devices, versions;
    JsonObject release{nullptr};
    RuntimeRef reuse;
    hstring directory, ipsw, runtime;
    enum Source { Online, Local, Prepared };
    int previous{-1};
    uint64_t fetchGeneration{}, generation{};

    void bind(Window const& owner, hstring const& title, hstring const& defaultStorage,
              std::function<void(Addition)> submit) {
        window = owner;
        directory = defaultStorage;
        storage.Text(directory);
        dialog.Title(box_value(title));
        dialog.PrimaryButtonText(tr(L"AddButton"));
        dialog.IsPrimaryButtonEnabled(false);
        dialog.DefaultButton(ContentDialogButton::Primary);
        dialog.Content(fields);
        dialog.CloseButtonText(tr(L"CancelButton"));
        auto weak = weak_from_this();
        dialog.PrimaryButtonClick([weak,submit](auto&&,auto const& args) {
            if (auto self = weak.lock()) {
                if (!self->accept(submit)) args.Cancel(true);
            }
        });
        find<Button>(fields,L"BrowseStorage").Click([weak](auto&&,auto&&) {
            if (auto self = weak.lock()) self->choose(self->storage,false);
        });
        find<Button>(fields,L"BrowseSource").Click([weak](auto&&,auto&&) {
            if (auto self = weak.lock()) self->choose(self->path,self->previous == Local);
        });
        fields.SizeChanged([weak](auto&&,auto const& args) {
            if (auto self = weak.lock()) {
                auto width = args.NewSize().Width;
                self->source.MaxColumns(width < 356 ? 1 : 3);
                auto first = GridLengthHelper::FromValueAndType(width < 324 ? 2 : 3,GridUnitType::Star);
                for (auto grid : {self->onlinePanel,self->estimate}) grid.ColumnDefinitions().GetAt(0).Width(first);
            }
        });
        source.Loaded([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->updateSource(); });
        source.SelectionChanged([weak](auto&&,auto&&) {
            if (auto self = weak.lock(); self && self->source.IsLoaded()) self->updateSource();
        });
        storage.TextChanging([weak](auto&&,auto&&) {
            if (auto self = weak.lock(); self && self->previous == Online) self->estimateDownload(true);
        });
        path.TextChanging([weak](auto&&,auto&&) {
            if (auto self = weak.lock(); self && self->previous != Online) {
                self->formError.IsOpen(false);
                self->dialog.IsPrimaryButtonEnabled(self->previous == Prepared || !self->path.Text().empty());
            }
        });
        device.SelectionChanged([weak](auto&&,auto&&) {
            if (auto self = weak.lock(); self && self->previous == Online) self->fetchOnline();
        });
        version.SelectionChanged([weak](auto&&,auto&&) {
            if (auto self = weak.lock(); self && self->previous == Online) self->estimateDownload(false);
        });
        retry.Click([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->loadSource(); });
    }

    void choose(TextBox const& field, bool file) {
        try { browse(hwnd(window),field,file); }
        catch (hresult_error const&) { fail(L"picker"); }
    }

    void fail(hstring const& code, bool canRetry = false) {
        visible(retry,canRetry);
        formError.Message(error(code));
        formError.IsOpen(true);
    }

    void resetSelection() {
        ++generation;
        release = nullptr;
        reuse = {};
        visible(estimate,false);
        formError.IsOpen(false);
        dialog.IsPrimaryButtonEnabled(false);
    }

    void updateSource() {
        int index = source.SelectedIndex();
        if (index < 0 || previous == index) return;
        if (previous == Local) ipsw = path.Text();
        if (previous == Prepared) runtime = path.Text();
        previous = index;
        ++fetchGeneration;
        resetSelection();
        visible(find<Grid>(fields,L"StorageRow"),index != Prepared);
        visible(find<Grid>(fields,L"PathRow"),index != Online);
        visible(onlinePanel,index == Online);
        path.Header(box_value(tr(index == Prepared ? L"RuntimeFolder" : L"FilePath")));
        path.Text(index == Prepared ? runtime : ipsw);
        if (index == Online) loadSource();
        else dialog.IsPrimaryButtonEnabled(index == Prepared || !path.Text().empty());
    }

    void loadSource() {
        if (!devices.Size() || (device.SelectedIndex() >= 0 && !versions.Size())) fetchOnline();
        else estimateDownload(false);
    }

    fire_and_forget fetchOnline() {
        auto alive = shared_from_this();
        auto token = ++fetchGeneration;
        resetSelection();
        versions = JsonArray();
        version.Items().Clear();
        version.IsEnabled(false);
        auto index = device.SelectedIndex();
        Grid::SetColumn(loading,index < 0 ? 0 : 1);
        visible(loading,true);
        auto req = op(L"online");
        if (index >= 0) put(req,L"device",devices.GetObjectAt(index).GetNamedString(L"device"));
        apartment_context ui;
        co_await resume_background();
        auto result = call(req);
        co_await ui;
        if (token != fetchGeneration) co_return;
        visible(loading,false);
        if (!result.GetNamedBoolean(L"ok")) { fail(result.GetNamedString(L"error"),true); co_return; }
        if (index < 0) {
            devices = result.GetNamedArray(L"items");
            for (auto const& item : devices) device.Items().Append(box_value(modelLabel(item.GetObject())));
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

    fire_and_forget estimateDownload(bool editing) {
        auto alive = shared_from_this();
        resetSelection();
        auto index = version.SelectedIndex();
        if (index < 0) co_return;
        auto token = generation;
        auto req = op(L"catalog");
        put(req,L"storage",storage.Text());
        apartment_context ui;
        if (editing) {
            co_await resume_after(350ms);
            co_await ui;
            if (token != generation) co_return;
        }
        co_await resume_background();
        auto info = call(req);
        co_await ui;
        if (token != generation) co_return;
        if (!info.GetNamedBoolean(L"ok")) { fail(info.GetNamedString(L"error"),true); co_return; }
        release = versions.GetObjectAt(index);
        for (auto const& item : info.GetNamedArray(L"runtimes")) {
            auto r = item.GetObject();
            if (r.GetNamedBoolean(L"ready",true) && r.GetNamedString(L"board") == release.GetNamedString(L"board") &&
                r.GetNamedString(L"version") == release.GetNamedString(L"version") &&
                r.GetNamedString(L"build") == release.GetNamedString(L"build")) {
                reuse = RuntimeRef::from(r);
                break;
            }
        }
        auto size = uint64_t(release.GetNamedNumber(L"size"));
        find<TextBlock>(fields,L"SourceSize").Text(reuse.path.empty() ?
            format(L"DownloadSize",{gibibytes(size)}) : tr(L"Reusing"));
        auto space = find<TextBlock>(fields,L"Space");
        visible(space,reuse.path.empty());
        if (reuse.path.empty()) space.Text(format(L"RequiredSpace",{gibibytes(size + wsm::prepareSpace)}));
        visible(estimate,true);
        dialog.IsPrimaryButtonEnabled(true);
    }

    bool accept(std::function<void(Addition)> const& submit) {
        if (previous < 0 || (previous == Online && !release)) return false;
        if (previous != Online && path.Text().empty()) {
            fail(previous == Local ? L"invalid_ipsw" : L"invalid_runtime");
            path.Focus(FocusState::Programmatic);
            return false;
        }
        Addition task;
        put(task.request,L"storage",previous == Prepared ? directory : storage.Text());
        if (previous == Online) {
            task.label = modelLabel(devices.GetObjectAt(device.SelectedIndex()));
            task.version = versionLabel(release);
            if (reuse.path.empty()) {
                task.path = storage.Text();
                task.request.SetNamedValue(L"release",release);
            } else {
                task.path = reuse.path;
                put(task.request,L"runtime",reuse.path);
                put(task.request,L"runtimeId",reuse.id);
            }
        } else {
            task.path = path.Text();
            auto leaf = std::filesystem::path(task.path.c_str()).lexically_normal();
            if (leaf.filename().empty()) leaf = leaf.parent_path();
            task.label = hstring{leaf.filename().wstring()};
            if (task.label.empty()) task.label = tr(previous == Local ? L"FilePath" : L"RuntimeFolder");
            put(task.request,previous == Local ? L"ipsw" : L"runtime",task.path);
        }
        submit(std::move(task));
        return true;
    }
};

bool samePath(hstring const& a, hstring const& b) {
    if (a.empty() || b.empty()) return false;
    auto normalize = [](hstring const& text) {
        auto p = std::filesystem::path(text.c_str()).lexically_normal();
        return p.has_filename() ? p : p.parent_path();
    };
    return !_wcsicmp(normalize(a).c_str(),normalize(b).c_str());
}

struct Row {
    enum State { Ready, Unverified, Working, Paused, Failed };
    State state{Unverified};
    FrameworkElement card = view(L"RuntimeCard");
    MenuFlyoutItem use = find<MenuFlyoutItem>(card,L"UseFirmware");
    MenuFlyoutItem check = find<MenuFlyoutItem>(card,L"CheckFirmware");
    MenuFlyoutItem unlist = find<MenuFlyoutItem>(card,L"RemoveFirmware");
    MenuFlyoutItem erase = find<MenuFlyoutItem>(card,L"DeleteFirmware");
    Grid progress = find<Grid>(card,L"RowProgress");
    TextBlock stage = find<TextBlock>(card,L"Stage"), amount = find<TextBlock>(card,L"StageValue");
    ProgressBar bar = find<ProgressBar>(card,L"Bar");
    Button pause = find<Button>(card,L"Pause"), cancel = find<Button>(card,L"CancelVerify");
    RuntimeRef runtime;
    JsonObject request{nullptr};
    std::atomic_bool pauseRequested{};
    bool downloading{}, cancelling{};
    winrt::handle cancelEvent;
    uint64_t attempt{};

    void describe(hstring const& model, hstring const& build, hstring const& path) {
        AutomationProperties::SetName(card,format(L"FirmwareItemName",{model,build,path}));
        find<TextBlock>(card,L"SystemName").Text(model);
        find<TextBlock>(card,L"SystemVersion").Text(build);
        find<TextBlock>(card,L"SystemPath").Text(path);
    }

    void identify(JsonObject const& metadata) {
        describe(modelLabel(metadata),versionLabel(metadata),find<TextBlock>(card,L"SystemPath").Text());
    }

    bool removable() const {
        return !runtime.id.empty() && state != Working && state != Paused;
    }

    void change(State next, hstring const& failure = {}) {
        state = next;
        use.IsEnabled(state == Ready);
        check.IsEnabled(state == Ready || state == Unverified);
        unlist.IsEnabled(removable());
        erase.IsEnabled(removable());
        visible(progress,state == Working || state == Paused);
        visible(pause,downloading || state == Paused);
        if (downloading || state == Paused) {
            auto label = tr(state == Paused ? L"ResumeButton" : L"PauseDownload");
            AutomationProperties::SetName(pause,label);
            ToolTipService::SetToolTip(pause,box_value(label));
            find<SymbolIcon>(card,L"TransferIcon").Symbol(state == Paused ? Symbol::Play : Symbol::Pause);
            pause.IsEnabled(true);
        }
        visible(cancel,false);
        if (state == Paused) {
            stage.Text(error(L"download_paused"));
            bar.IsIndeterminate(false);
        }
        visible(find<Grid>(card,L"RowProblem"),state == Failed || state == Unverified);
        if (state == Failed || state == Unverified) {
            if (state == Unverified || !failure.empty())
                find<TextBlock>(card,L"RowError").Text(state == Failed ? error(failure) : tr(L"NeedsVerification"));
            visible(find<Button>(card,L"DismissTask"),state == Failed && runtime.id.empty());
        }
    }

    void report(hstring const& phase, uint64_t done = 0, uint64_t total = 0) {
        if (state != Working || cancelling || pauseRequested) return;
        stage.Text(tr(L"Stage_" + phase));
        amount.Text(total ? format(L"StageAmount",{gibibytes(done),gibibytes(total)}) : hstring{});
        bar.IsIndeterminate(!total);
        if (total) bar.Value(100.0 * done / total);
        visible(cancel,phase == L"verify" && bool(cancelEvent));
        cancel.IsEnabled(true);
    }

    void pauseDownload() {
        if (!downloading || pauseRequested.exchange(true)) return;
        stage.Text(tr(L"Pausing"));
        pause.IsEnabled(false);
    }

    void cancelVerify() {
        if (state != Working || !cancelEvent || !SetEvent(cancelEvent.get())) return;
        cancelling = true;
        cancel.IsEnabled(false);
        stage.Text(tr(L"CancellingVerify"));
    }

    void catalogEntry(JsonObject const& entry) {
        request = nullptr;
        runtime = RuntimeRef::from(entry);
        describe(modelLabel(entry),versionLabel(entry),runtime.path);
        change(entry.GetNamedBoolean(L"ready",true) ? Ready : Unverified);
    }
};
using Item = std::shared_ptr<Row>;

struct Library : FirmwarePage, std::enable_shared_from_this<Library> {
    Window window{nullptr};
    FrameworkElement root = view(L"FirmwarePage");
    Button add = find<Button>(root,L"AddFirmware");
    ListView list = find<ListView>(root,L"Runtimes");
    InfoBar message = find<InfoBar>(root,L"LibraryError");
    std::function<void(RuntimeRef const&)> use;
    std::function<void()> changed, onReady;
    std::shared_ptr<AddForm> form;
    std::vector<Item> rows;
    hstring directory;
    uint64_t generation{};
    std::function<void()> closing;
    bool closed{};

    FrameworkElement content() const override { return root; }

    void bind() {
        auto weak = weak_from_this();
        AutomationProperties::SetLabeledBy(add,find<TextBlock>(root,L"AddLabel"));
        add.Click([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->openDialog(); });
        find<Button>(root,L"RetryLibrary").Click([weak](auto&&,auto&&) {
            if (auto self = weak.lock()) self->load();
        });
        root.SizeChanged([weak](auto&&,auto&&) { if (auto self = weak.lock()) self->resizeDialog(); });
        window.Closed([weak](auto&&,auto&&) {
            if (auto self = weak.lock()) { self->closed = true; ++self->generation; }
        });
    }

    void resizeDialog() {
        if (form && root.XamlRoot())
            form->fields.Width(std::clamp(double(root.XamlRoot().Size().Width) - 104.0,180.0,432.0));
    }

    fire_and_forget openDialog() {
        if (form || closing || !root.XamlRoot()) co_return;
        auto alive = shared_from_this();
        form = std::make_shared<AddForm>();
        form->bind(window,find<TextBlock>(root,L"AddLabel").Text(),directory,
            [weak = weak_from_this()](Addition task) {
                if (auto self = weak.lock()) self->enqueue(std::move(task));
            });
        form->dialog.XamlRoot(root.XamlRoot());
        resizeDialog();
        try { co_await form->dialog.ShowAsync(); }
        catch (hresult_error const&) { if (!closed) problem(L"library_error"); }
        ++form->fetchGeneration;
        ++form->generation;
        form.reset();
    }

    void problem(hstring const& code) {
        message.Severity(InfoBarSeverity::Error);
        message.Message(error(code));
        visible(find<Button>(root,L"RetryLibrary"),true);
        message.IsOpen(true);
    }

    Item byPath(hstring const& path) const {
        for (auto const& row : rows) if (samePath(row->runtime.path,path)) return row;
        return {};
    }

    bool available(RuntimeRef const& runtime) const override {
        auto row = byPath(runtime.path);
        return !row || (row->state == Row::Ready && row->runtime.id == runtime.id);
    }

    void layout() {
        bool empty = rows.empty();
        visible(find<StackPanel>(root,L"Empty"),empty);
        visible(list,!empty);
        Grid::SetRow(add,empty ? 4 : 0);
        Grid::SetColumn(add,empty ? 0 : 1);
        Grid::SetColumnSpan(add,empty ? 2 : 1);
        add.HorizontalAlignment(empty ? HorizontalAlignment::Center : HorizontalAlignment::Right);
    }

    void remove(Item const& row) {
        uint32_t index;
        if (list.Items().IndexOf(row->card,index)) list.Items().RemoveAt(index);
        std::erase(rows,row);
        layout();
    }

    Item newRow(bool first) {
        auto row = std::make_shared<Row>();
        auto bind = [weak = weak_from_this(),item = std::weak_ptr<Row>(row)](auto control, auto action) {
            control.Click([weak,item,action](auto&&,auto&&) {
                auto self = weak.lock();
                auto row = item.lock();
                if (self && row && !self->closing) action(*self,row);
            });
        };
        bind(row->use,[](Library& page,Item const& row) {
            if (row->state == Row::Ready) page.use(row->runtime);
        });
        bind(row->check,[](Library& page,Item const& row) { page.verify(row); });
        bind(row->unlist,[](Library& page,Item const& row) { page.confirmRemoval(row,false); });
        bind(row->erase,[](Library& page,Item const& row) { page.confirmRemoval(row,true); });
        bind(row->pause,[](Library& page,Item const& row) {
            if (row->state == Row::Paused) page.run(row);
            else row->pauseDownload();
        });
        bind(row->cancel,[](Library&, Item const& row) { row->cancelVerify(); });
        bind(find<Button>(row->card,L"RetryFirmware"),[](Library& page,Item const& row) {
            if (row->request) page.run(row);
            else page.verify(row);
        });
        bind(find<Button>(row->card,L"DismissTask"),[](Library& page,Item const& row) {
            if (row->state == Row::Failed && row->runtime.id.empty()) page.remove(row);
        });
        rows.push_back(row);
        if (first) list.Items().InsertAt(0,row->card);
        else list.Items().Append(row->card);
        return row;
    }

    void refresh(hstring const& storage, std::function<void()> ready) override {
        directory = storage;
        if (ready) onReady = std::move(ready);
        load();
    }

    fire_and_forget load() {
        auto alive = shared_from_this();
        auto token = ++generation;
        auto req = op(L"catalog");
        put(req,L"storage",directory);
        apartment_context ui;
        co_await resume_background();
        auto result = call(req);
        co_await ui;
        if (token != generation || closed) co_return;
        if (!result.GetNamedBoolean(L"ok")) problem(result.GetNamedString(L"error"));
        else {
            if (message.Severity() == InfoBarSeverity::Error || !active()) message.IsOpen(false);
            // Keep each running, paused or failed row and its controls alive
            // while navigating, refreshing, or finishing a different task.
            auto previous = rows;
            for (auto const& value : result.GetNamedArray(L"runtimes")) {
                auto entry = value.GetObject();
                auto row = byPath(entry.GetNamedString(L"runtime"));
                if (!row) row = newRow(false);
                std::erase(previous,row);
                if (!row->request && row->state != Row::Working) row->catalogEntry(entry);
            }
            for (auto const& row : previous) if (!row->request && row->state != Row::Working) remove(row);
        }
        layout();
        if (auto ready = std::exchange(onReady,{})) ready();
    }

    fire_and_forget confirmRemoval(Item row, bool permanent) {
        if (!row->removable() || form || !root.XamlRoot()) co_return;
        auto alive = shared_from_this();
        auto runtime = row->runtime;
        auto label = format(L"FirmwareLabel",{find<TextBlock>(row->card,L"SystemName").Text(),
                                               find<TextBlock>(row->card,L"SystemVersion").Text()});
        ContentDialog dialog;
        dialog.XamlRoot(root.XamlRoot());
        dialog.Title(box_value(permanent ? row->erase.Text() : row->unlist.Text()));
        dialog.Content(box_value(permanent ? format(L"DeleteFirmwarePrompt",{label,runtime.path})
                                          : format(L"RemoveFirmwarePrompt",{label,runtime.path})));
        dialog.PrimaryButtonText(tr(permanent ? L"DeleteButton" : L"RemoveButton"));
        dialog.CloseButtonText(tr(L"CancelButton"));
        dialog.DefaultButton(ContentDialogButton::Close);
        try {
            if (co_await dialog.ShowAsync() != ContentDialogResult::Primary) co_return;
        } catch (hresult_error const&) { co_return; }
        if (closed || closing || !row->removable() || byPath(runtime.path) != row ||
            row->runtime.id != runtime.id) co_return;

        auto req = op(permanent ? L"deleteFirmware" : L"removeFirmware");
        put(req,L"runtime",runtime.path);
        put(req,L"runtimeId",runtime.id);
        auto previous = row->state;
        ++row->attempt;
        row->cancelling = false;
        row->change(Row::Working);
        if (permanent) row->report(L"delete");
        else row->report(L"remove");
        message.IsOpen(false);
        changed();
        apartment_context ui;
        co_await resume_background();
        auto result = call(req);
        co_await ui;
        if (closed) co_return;
        if (!result.GetNamedBoolean(L"ok")) {
            row->change(previous);
            problem(result.GetNamedString(L"error"));
        } else {
            ++generation; // Discard catalog snapshots taken before the removal.
            remove(row);
            if (onReady) load();
            if (result.HasKey(L"cleanupPath")) {
                message.Severity(InfoBarSeverity::Warning);
                message.Message(format(L"FirmwareCleanupFailed",{result.GetNamedString(L"cleanupPath")}));
                visible(find<Button>(root,L"RetryLibrary"),false);
                message.IsOpen(true);
            } else if (!active() && message.Severity() == InfoBarSeverity::Informational) message.IsOpen(false);
        }
        changed();
    }

    void verify(Item const& row) {
        if (row->state != Row::Ready && row->state != Row::Unverified) return;
        auto req = op(L"prepareFirmware");
        put(req,L"storage",directory);
        put(req,L"runtime",row->runtime.path);
        put(req,L"runtimeId",row->runtime.id);
        row->request = req;
        run(row);
    }

    void enqueue(Addition task) {
        auto req = task.request;
        Item row;
        if (req.HasKey(L"runtime")) row = byPath(task.path);
        else {
            for (auto const& other : rows) {
                auto old = other->request;
                if (!old || !samePath(req.GetNamedString(L"storage"),old.GetNamedString(L"storage"))) continue;
                if (req.HasKey(L"ipsw") && samePath(task.path,old.GetNamedString(L"ipsw",L""))) row = other;
                if (req.HasKey(L"release") && old.HasKey(L"release") &&
                    req.GetNamedObject(L"release").GetNamedString(L"sha256") ==
                    old.GetNamedObject(L"release").GetNamedString(L"sha256")) row = other;
            }
        }
        if (!row) {
            row = newRow(true);
            row->describe(task.label,task.version,task.path);
        }
        layout();
        list.ScrollIntoView(row->card);
        if (row->state == Row::Working) return;
        if (req.HasKey(L"runtime")) {
            if (row->runtime.id.empty()) row->runtime = {task.path,req.GetNamedString(L"runtimeId",L"")};
            else put(req,L"runtimeId",row->runtime.id);
        }
        row->request = req;
        run(row);
    }

    fire_and_forget run(Item row) {
        if (row->state == Row::Working || closing || !row->request) co_return;
        auto alive = shared_from_this();
        auto attempt = ++row->attempt;
        auto req = JsonObject::Parse(row->request.Stringify());
        req.SetNamedValue(L"progress",JsonValue::CreateBooleanValue(true));
        GUID guid{};
        if (SUCCEEDED(CoCreateGuid(&guid))) {
            auto eventName = L"Local\\WSM.Verify." + to_hstring(winrt::guid{guid});
            row->cancelEvent.attach(CreateEventW(nullptr,TRUE,FALSE,eventName.c_str()));
            if (row->cancelEvent) put(req,L"cancelEvent",eventName);
        }
        row->pauseRequested = false;
        row->cancelling = false;
        row->downloading = req.HasKey(L"release") && !req.HasKey(L"ipsw");
        row->change(Row::Working);
        if (req.HasKey(L"runtime")) row->report(L"verify");
        else row->report(L"probe");
        changed();
        auto queue = DispatcherQueue::GetForCurrentThread();
        auto report = [queue,row,attempt](hstring phase, uint64_t done, uint64_t total) {
            queue.TryEnqueue([row,attempt,phase,done,total] {
                if (attempt == row->attempt) row->report(phase,done,total);
            });
        };
        auto identify = [queue,row,attempt](JsonObject const& info) {
            queue.TryEnqueue([row,attempt,info] {
                if (attempt == row->attempt && row->state == Row::Working) row->identify(info);
            });
        };
        apartment_context ui;
        co_await resume_background();
        JsonObject result{nullptr};
        hstring failure;
        try {
            if (req.HasKey(L"release")) {
                auto info = req.GetNamedObject(L"release");
                auto dir = req.GetNamedString(L"storage");
                wsm::preflight(true);
                if (row->pauseRequested) throw std::runtime_error("download_paused");
                auto preferences = call(op(L"list"));
                if (!preferences.GetNamedBoolean(L"ok")) throw std::runtime_error("library_error");
                auto threads = unsigned(preferences.GetNamedNumber(L"downloadThreads"));
                auto file = wsm::download(std::wstring{info.GetNamedString(L"url")},std::wstring{info.GetNamedString(L"sha256")},
                    uint64_t(info.GetNamedNumber(L"size")),std::wstring{dir},row->pauseRequested,
                    [report](uint64_t n,uint64_t all) {
                        if (n == all) report(L"hash",0,0);
                        else report(L"download",n,all);
                    },threads);
                put(req,L"ipsw",hstring{file});
                co_await ui;
                row->downloading = false;
                visible(row->pause,false);
                co_await resume_background();
                if (row->pauseRequested) throw std::runtime_error("download_paused");
            } else if (req.HasKey(L"ipsw")) {
                auto inspect = op(L"inspect");
                put(inspect,L"ipsw",req.GetNamedString(L"ipsw"));
                auto info = call(inspect);
                if (!info.GetNamedBoolean(L"ok")) throw std::runtime_error(to_string(info.GetNamedString(L"error")));
                req.SetNamedValue(L"release",info);
                identify(info);
            }
            result = call(req,[report,identify](std::string const& line) {
                auto event = JsonObject::Parse(to_hstring(line));
                if (event.HasKey(L"model")) identify(event);
                report(event.GetNamedString(L"stage"),uint64_t(event.GetNamedNumber(L"done",0.0)),
                    uint64_t(event.GetNamedNumber(L"total",0.0)));
            });
            if (!result.GetNamedBoolean(L"ok")) failure = result.GetNamedString(L"error");
        } catch (std::runtime_error const& e) { failure = to_hstring(e.what()); }
          catch (...) { failure = L"install_failed"; }
        co_await ui;
        row->cancelEvent.close();
        // A pause can arrive while the preflight or a network error is
        // returning to this thread. Respect it until we enter preparation.
        if (row->downloading && row->pauseRequested) failure = L"download_paused";
        row->downloading = false;
        if (failure.empty()) {
            auto other = byPath(result.GetNamedString(L"runtime"));
            if (other && other != row) {
                if (other->state != Row::Working) other->catalogEntry(result);
                remove(row);
            } else row->catalogEntry(result);
            load();
        } else if (failure == L"download_paused") row->change(Row::Paused);
        else row->change(Row::Failed,failure);
        changed();
        if (!active()) {
            if (message.Severity() == InfoBarSeverity::Informational) message.IsOpen(false);
            if (closing) std::exchange(closing,{})();
        }
    }

    bool active() const {
        return std::ranges::any_of(rows,[](auto const& row) { return row->state == Row::Working; });
    }

    bool canClose(std::function<void()> onPaused) override {
        if (form) form->dialog.Hide();
        if (!active()) return true;
        for (auto const& row : rows) {
            if (row->state == Row::Working && !row->downloading) {
                message.Severity(InfoBarSeverity::Informational);
                message.Message(tr(L"StopDuringInstall"));
                visible(find<Button>(root,L"RetryLibrary"),false);
                message.IsOpen(true);
                return false;
            }
        }
        closing = std::move(onPaused);
        for (auto const& row : rows) row->pauseDownload();
        return false;
    }
};
}

std::shared_ptr<FirmwarePage> firmwarePage(Window const& owner, hstring const& storage,
    std::function<void(RuntimeRef const&)> use, std::function<void()> changed) {
    auto page = std::make_shared<Library>();
    page->window = owner;
    page->directory = storage;
    page->use = std::move(use);
    page->changed = std::move(changed);
    page->bind();
    return page;
}
}
