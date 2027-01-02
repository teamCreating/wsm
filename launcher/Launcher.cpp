#include "pch.h"
#include "App.xaml.h"
#include "Ui.h"
#include "Creation.h"
#include "Details.h"
#include "Preflight.h"
#include <winrt/Microsoft.UI.Xaml.Automation.h>
#include <winrt/Microsoft.UI.Xaml.Controls.Primitives.h>
#include <winrt/Microsoft.UI.Xaml.Media.Imaging.h>
#include <winrt/Windows.Storage.h>
#include <winrt/Windows.Storage.Streams.h>
#include <winrt/Windows.UI.h>
#include <winrt/Microsoft.UI.Xaml.Input.h>
#include <winrt/Windows.System.h>
#include <commctrl.h>
#include <shellapi.h>
#include <windowsx.h>
#include <wtsapi32.h>
#include <algorithm>
#include <cmath>
#include <filesystem>
#include <map>
#include <set>
#include <vector>

#pragma comment(lib, "Wtsapi32.lib")

namespace {
using namespace ui;
using namespace std::chrono_literals;
using Microsoft::UI::Xaml::Automation::AutomationProperties;
using Microsoft::UI::Xaml::Media::Imaging::WriteableBitmap;

wsm::Guest guest(JsonObject const& obj) {
    auto field = [&](auto key) { return std::wstring{obj.GetNamedString(key)}; };
    return {field(L"id"),field(L"name"),field(L"runtimeId"),field(L"runtime"),field(L"data"),field(L"dataKey")};
}

void label(FrameworkElement const& control, hstring const& key) {
    AutomationProperties::SetName(control,tr(key));
    ToolTipService::SetToolTip(control,box_value(tr(key)));
}

struct Launcher {
    wsm::LauncherChannel inbox;
    DispatcherTimer timer, settingsDelay;
    Window main{nullptr};
    FrameworkElement library{nullptr}, overview{nullptr}, prefs{nullptr}, home{nullptr};
    TitleBar caption{nullptr};
    std::vector<hstring> history;
    hstring current;
    bool goingBack{};
    NavigationView nav{nullptr};
    Frame frame{nullptr};
    std::shared_ptr<Creation> form;
    std::shared_ptr<FirmwarePage> firmware;
    std::map<hstring,Window> editors;
    std::map<hstring,JsonObject> records;
    std::map<hstring,NavigationViewItem> items;
    std::map<hstring,wsm::Session> sessions;
    std::map<hstring,hstring> failures;
    std::map<hstring,wsm::SessionProgress> progress;
    std::set<hstring> starting, removing, removed;
    hstring selected, subscribed, storage, pendingSelection;
    unsigned downloadThreads{6};
    enum class CloseAction { None, Hide, Exit };
    CloseAction closeAfterSave{CloseAction::None};
    bool settingsDirty{}, savingSettings{};
    std::vector<std::function<void()>> settingsWaiters;
    WriteableBitmap bitmap{nullptr};
    bool switching{}, loading{}, selecting{}, hasFrame{}, locked{};
    uint64_t retryAfter{};
    static constexpr UINT trayMessage = WM_APP + 42;
    UINT taskbarCreated = RegisterWindowMessageW(L"TaskbarCreated");
    bool trayAdded{}, background{};
    Window trayHost{nullptr};
    MenuFlyout trayFlyout{nullptr};
    uint64_t retryTrayAfter{};

    void updateTray() {
        if (trayAdded || !main || GetTickCount64() < retryTrayAfter) return;
        retryTrayAfter = GetTickCount64() + 5000;
        NOTIFYICONDATAW icon{sizeof(icon)};
        icon.hWnd = hwnd(main);
        icon.uID = 1;
        icon.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        icon.uCallbackMessage = trayMessage;
        wcsncpy_s(icon.szTip,tr(L"AppName").c_str(),_TRUNCATE);
        icon.hIcon = appIcon(GetSystemMetrics(SM_CXSMICON));
        if (!icon.hIcon) return;
        trayAdded = Shell_NotifyIconW(NIM_ADD,&icon) != FALSE;
        if (trayAdded) {
            icon.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION,&icon);
        }
    }

    void removeTray(HWND owner) noexcept {
        if (trayAdded) {
            NOTIFYICONDATAW icon{sizeof(icon)};
            icon.hWnd = owner;
            icon.uID = 1;
            Shell_NotifyIconW(NIM_DELETE,&icon);
        }
        trayAdded = false;
        retryTrayAfter = 0;
    }

    void createTrayHost() {
        // A flyout needs an active XamlRoot even when the launcher is hidden.
        trayHost = Window();
        auto window = trayHost.AppWindow();
        auto presenter = Microsoft::UI::Windowing::OverlappedPresenter::CreateForContextMenu();
        presenter.SetBorderAndTitleBar(false,false);
        presenter.IsResizable(false);
        presenter.IsAlwaysOnTop(true);
        window.SetPresenter(presenter);

        // Hide the anchor from the taskbar and Alt+Tab. The unconstrained
        // flyout renders in its own popup, independently of the anchor's alpha.
        auto h = hwnd(trayHost);
        auto style = GetWindowLongPtrW(h,GWL_EXSTYLE) & ~WS_EX_APPWINDOW;
        SetWindowLongPtrW(h,GWL_EXSTYLE,style | WS_EX_TOOLWINDOW | WS_EX_LAYERED);
        check_bool(SetLayeredWindowAttributes(h,0,0,LWA_ALPHA));

        Grid anchor;
        anchor.Loaded([this](auto&&,auto&&) { showTrayFlyout(); });
        trayHost.Content(anchor);
        trayFlyout = MenuFlyout();
        trayFlyout.ShouldConstrainToRootBounds(false);
        trayFlyout.Closed([this](auto&&,auto&&) {
            if (trayHost) trayHost.AppWindow().Hide();
        });
        trayHost.Activated([this](auto&&,auto const& args) {
            if (args.WindowActivationState() == WindowActivationState::Deactivated && trayFlyout)
                trayFlyout.Hide();
        });
        window.Closing([this](auto&&,auto const& args) {
            args.Cancel(true);
            trayFlyout.Hide();
        });
    }

    void destroyTrayHost() {
        if (auto host = std::exchange(trayHost,nullptr)) host.Close();
        trayFlyout = nullptr;
    }

    void showTrayFlyout() {
        if (!trayHost || !trayHost.AppWindow().IsVisible() || trayFlyout.IsOpen()) return;
        try {
            trayFlyout.ShowAt(trayHost.Content(),Windows::Foundation::Point{0,0});
        } catch (hresult_error const&) {
            trayHost.AppWindow().Hide();
        }
    }

    void trayMenu(POINT at) {
        if (!trayHost) {
            try { createTrayHost(); }
            catch (...) { destroyTrayHost(); throw; }
        }
        if (trayFlyout.IsOpen()) return;
        auto entries = trayFlyout.Items();
        entries.Clear();
        auto add = [&](hstring const& id, hstring const& text, IconElement const& icon, auto invoke) {
            MenuFlyoutItem item;
            AutomationProperties::SetAutomationId(item,id);
            item.Text(text);
            item.Icon(icon);
            item.Click([this,invoke](auto&&,auto&&) { afterInvoke(invoke); });
            entries.Append(item);
        };
        add(L"TrayShow",tr(L"AppName"),SymbolIcon(Symbol::Home),[this] { openMain(); });
        if (!sessions.empty()) entries.Append(MenuFlyoutSeparator());
        for (auto const& [id,session] : sessions) {
            add(L"TrayGuest_" + id,records.at(id).GetNamedString(L"name"),view(L"InstanceIcon").as<PathIcon>(),[this,id] {
                if (auto it = sessions.find(id); it != sessions.end()) it->second.activate();
            });
        }
        entries.Append(MenuFlyoutSeparator());
        add(L"TrayExit",tr(L"TrayExit"),SymbolIcon(Symbol::Cancel),[this] { closeMain(CloseAction::Exit); });

        // Shell coordinates are physical pixels. WinUI handles scaling and
        // edge placement on the monitor containing the notification icon.
        if (at.x == -1 && at.y == -1) {
            NOTIFYICONIDENTIFIER icon{sizeof(icon),hwnd(main),1};
            RECT bounds{};
            if (SUCCEEDED(Shell_NotifyIconGetRect(&icon,&bounds)))
                at = {(bounds.left + bounds.right) / 2,(bounds.top + bounds.bottom) / 2};
            else GetCursorPos(&at);
        }
        trayHost.AppWindow().MoveAndResize({at.x,at.y,1,1});
        activate(trayHost);
        // First activation finishes asynchronously in the anchor's Loaded event.
        if (trayHost.Content().as<FrameworkElement>().IsLoaded()) showTrayFlyout();
    }

    static LRESULT CALLBACK sessionMessage(HWND h, UINT msg, WPARAM w, LPARAM l,
                                            UINT_PTR id, DWORD_PTR context) noexcept {
        auto self = reinterpret_cast<Launcher*>(context);
        if (self->taskbarCreated && msg == self->taskbarCreated) {
            self->trayAdded = false;
            self->retryTrayAfter = 0;
        }
        if (msg == trayMessage) {
            try {
                switch (LOWORD(l)) {
                case NIN_SELECT:
                case NIN_KEYSELECT: self->openMain(); break;
                case WM_CONTEXTMENU: self->trayMenu({GET_X_LPARAM(w),GET_Y_LPARAM(w)}); break;
                }
            } catch (...) {}
            return 0;
        }
        if (msg == WM_GETMINMAXINFO) {
            auto result = DefSubclassProc(h,msg,w,l);
            // Leave room for the title bar and both navigation groups. WinUI
            // can fail layout while shrinking through a near-empty viewport.
            auto& minimum = reinterpret_cast<MINMAXINFO*>(l)->ptMinTrackSize;
            auto dpi = GetDpiForWindow(h);
            minimum.x = std::max<LONG>(minimum.x,MulDiv(360,dpi,96));
            minimum.y = std::max<LONG>(minimum.y,MulDiv(280,dpi,96));
            return result;
        }
        if (msg == WM_WTSSESSION_CHANGE) {
            if (w == WTS_SESSION_LOCK || w == WTS_CONSOLE_DISCONNECT || w == WTS_REMOTE_DISCONNECT) {
                self->locked = true;
                try { self->clearPreview(); } catch (...) {}
            } else if (w == WTS_SESSION_UNLOCK || w == WTS_CONSOLE_CONNECT || w == WTS_REMOTE_CONNECT) {
                self->locked = false;
            }
        } else if (msg == WM_NCDESTROY) {
            self->removeTray(h);
            WTSUnRegisterSessionNotification(h);
            RemoveWindowSubclass(h,sessionMessage,id);
        }
        return DefSubclassProc(h,msg,w,l);
    }

    void run() {
        if (!inbox.primary()) {
            Application::Current().Exit();
            return;
        }
        handleCommand(inbox.poll());
        timer.Interval(150ms);
        timer.Tick([this](auto&&,auto&&) { tick(); });
        timer.Start();
        settingsDelay.Interval(400ms);
        settingsDelay.Tick([this](auto&&,auto&&) { saveSettings(); });
    }

    void handleCommand(wsm::LauncherCommand const& cmd) {
        // Honor the activation request now. A later list reply must not take
        // focus back from a window the user opened while the store was busy.
        if (!cmd.edit) openMain();
        refresh(cmd);
    }

    void afterInvoke(std::function<void()> action) {
        // Let the invoking button or NavigationView finish its focus handling
        // before activating another window or entering a native modal loop.
        main.DispatcherQueue().TryEnqueue([this, origin = library, action = std::move(action)] {
            if (origin == library) action();
        });
    }

    void openMain() {
        if (main) {
            if (background) {
                background = false;
                main.AppWindow().Show();
            }
            activate(main);
            return;
        }
        main = Window();
        locked = false;
        if (SetWindowSubclass(hwnd(main),sessionMessage,1,reinterpret_cast<DWORD_PTR>(this)))
            WTSRegisterSessionNotification(hwnd(main),NOTIFY_FOR_THIS_SESSION);
        library = view(L"Library");
        nav = library.as<NavigationView>();
        frame = find<Frame>(library,L"PageFrame");
        overview = view(L"Overview");
        prefs = view(L"Preferences");
        home = view(L"Home");
        // ScrollViewer measures its child at the desired width before arranging
        // it. Keep the centered column bounded by the actual content viewport.
        auto column = [](FrameworkElement const& page, hstring const& name) {
            auto panel = find<StackPanel>(page,name);
            page.SizeChanged([panel](auto&&,auto const& args) {
                panel.Width(std::min(792.0, double(args.NewSize().Width)));
            });
        };
        column(home,L"Welcome");
        column(prefs,L"SettingsContent");
        auto art = find<Image>(home,L"WorkspaceArt");
        auto title = find<TextBlock>(home,L"WelcomeTitle");
        find<Grid>(home,L"WelcomeHeader").SizeChanged([art,title](auto&&,auto const& args) {
            double width = args.NewSize().Width;
            // Reserve one line for the title before sizing the illustration.
            constexpr double titleWidth = 430, minArtWidth = 170;
            bool stacked = width < titleWidth + minArtWidth;
            art.MaxWidth(stacked ? std::min(192.0, width * 0.4) : std::min(width - titleWidth, 256.0));
            if (stacked == (Grid::GetRow(art) == 0)) return;
            Grid::SetRow(art,stacked ? 0 : 1);
            Grid::SetColumn(art,stacked ? 0 : 1);
            title.HorizontalAlignment(stacked ? HorizontalAlignment::Center : HorizontalAlignment::Left);
            title.TextAlignment(stacked ? TextAlignment::Center : TextAlignment::Left);
        });
        auto homeAction = [this](auto id, auto label, auto invoke) {
            auto action = find<Button>(home,id);
            AutomationProperties::SetLabeledBy(action,find<TextBlock>(home,label));
            action.Click([invoke](auto&&,auto&&) { invoke(); });
        };
        homeAction(L"NewInstance",L"HomeCreate",[this] { create(); });
        homeAction(L"ImportInstance",L"HomeImport",[this] {
            afterInvoke([this] { importInstance(); });
        });
        homeAction(L"ManageFirmware",L"HomeFirmware",[this] { navigate(L"firmware"); });
        caption = windowFrame(main,library,tr(L"AppName"));
        caption.IsBackButtonVisible(true);
        caption.IsBackButtonEnabled(false);
        caption.IsPaneToggleButtonVisible(true);
        caption.PaneToggleRequested([this](auto&&,auto&&) { nav.IsPaneOpen(!nav.IsPaneOpen()); });
        caption.BackRequested([this](auto&&,auto&&) { back(); });
        // The navigation view spans the whole page. Its back shortcuts must not
        // create an automatic tooltip over unrelated controls.
        library.KeyboardAcceleratorPlacementMode(Input::KeyboardAcceleratorPlacementMode::Hidden);
        auto accelerator = [this](Windows::System::VirtualKey key, Windows::System::VirtualKeyModifiers mods) {
            Input::KeyboardAccelerator shortcut;
            shortcut.Key(key);
            shortcut.Modifiers(mods);
            shortcut.Invoked([this](auto&&,auto const& e) { e.Handled(back()); });
            library.KeyboardAccelerators().Append(shortcut);
        };
        accelerator(Windows::System::VirtualKey::Left,Windows::System::VirtualKeyModifiers::Menu);
        accelerator(Windows::System::VirtualKey::GoBack,Windows::System::VirtualKeyModifiers::None);
        nav.ItemInvoked([this](auto&&,auto const& args) {
            if (args.InvokedItemContainer() == find<NavigationViewItem>(library,L"Add")) create();
        });
        nav.SelectionChanged([this](auto&&, auto const& args) {
            if (switching || !args.SelectedItem()) return;
            auto item = args.SelectedItem().template as<NavigationViewItem>();
            if (item == find<NavigationViewItem>(library,L"HomeItem")) navigate(L"home");
            else if (item == find<NavigationViewItem>(library,L"Firmware")) navigate(L"firmware");
            else if (item == find<NavigationViewItem>(library,L"Settings")) navigate(L"settings");
            else if (item.Tag()) select(unbox_value<hstring>(item.Tag()), true);
        });
        find<Button>(library,L"Reload").Click([this](auto&&,auto&&) { refresh({}); });
        find<Button>(overview,L"Primary").Click([this](auto&&,auto&&) { start(selected); });
        find<Button>(overview,L"Edit").Click([this](auto&&,auto&&) {
            afterInvoke([this,id = selected] { edit(id); });
        });
        auto preview = find<Button>(overview,L"Preview");
        label(preview,L"PreviewName");
        preview.Click([this](auto&&,auto&&) {
            if (auto it = sessions.find(selected); it != sessions.end()) it->second.activate();
        });
        preview.SizeChanged([](auto const& sender, auto const& e) {
            if (e.NewSize().Width > 0) sender.template as<Button>().Height(e.NewSize().Width * 9 / 16);
        });
        overview.SizeChanged([this](auto&&,auto const& e) {
            bool narrow = e.NewSize().Width < 610;
            auto layout = find<Grid>(overview,L"Layout");
            auto preview = find<Button>(overview,L"Preview");
            Grid::SetRow(preview,narrow ? 1 : 0);
            Grid::SetColumn(preview,narrow ? 0 : 1);
            Grid::SetColumnSpan(preview,narrow ? 2 : 1);
            Grid::SetColumnSpan(find<StackPanel>(layout,L"Actions"),narrow ? 2 : 1);
        });
        find<Button>(prefs,L"Browse").Click([this](auto&&,auto&&) {
            try { browse(hwnd(main),find<TextBox>(prefs,L"Storage")); }
            catch (hresult_error const&) { problem(L"picker"); }
        });
        auto changed = [this](auto&&,auto&&) {
            // Initial values are populated before switching to the settings page.
            if (current != L"settings") return;
            find<InfoBar>(prefs,L"Result").IsOpen(false);
            settingsDirty = true;
            settingsDelay.Stop();
            settingsDelay.Start();
        };
        find<TextBox>(prefs,L"Storage").TextChanging(changed);
        find<NumberBox>(prefs,L"DownloadThreads").ValueChanged(changed);
        main.AppWindow().Closing([this](auto&&,auto const& args) {
            // Keep the tray owner and its pages alive across ordinary window closes.
            args.Cancel(true);
            closeMain(CloseAction::Hide);
        });
        main.Closed([this](auto&&,auto&&) {
            removeTray(hwnd(main));
            destroyTrayHost();
            background = false;
            firmware.reset();
            main = nullptr;
            nav = nullptr;
            frame = nullptr;
            library = overview = prefs = home = nullptr;
            caption = nullptr;
            history.clear();
            current.clear();
            items.clear();
        });
        auto dpi = GetDpiForWindow(hwnd(main));
        main.AppWindow().Resize({MulDiv(1080,dpi,96),MulDiv(690,dpi,96)});
        main.Activate();
        updateTray();
    }

    void closeMain(CloseAction action) {
        // NumberBox commits typed input on focus loss.
        if (current == L"settings") find<Button>(prefs,L"Browse").Focus(FocusState::Programmatic);
        if (firmware && !firmware->canClose([this,action] { closeMain(action); })) {
            if (background) openMain();
            navigate(L"firmware");
            return;
        }
        if (settingsDirty) saveSettings();
        if (savingSettings) {
            closeAfterSave = action;
            return;
        }
        clearPreview();
        if (action == CloseAction::Exit) {
            main.Close();
        } else {
            background = true;
            main.AppWindow().Hide();
        }
    }

    float record(hstring const& destination) {
        float offset{};
        if (!current.empty() && current != destination) {
            if (current == L"settings" && settingsDirty) saveSettings();
            if (!goingBack) {
                if (history.size() == 100) history.erase(history.begin());
                history.push_back(current);
            }
            offset = goingBack ? -28.0f : 28.0f;
        }
        current = destination;
        caption.IsBackButtonEnabled(!history.empty());
        return offset;
    }

    void navigate(hstring const& destination) {
        bool welcome = destination == L"home";
        bool systems = destination == L"firmware";
        if (!welcome && !systems && destination != L"settings") return select(destination,true);
        switching = true;
        nav.SelectedItem(find<NavigationViewItem>(library,welcome ? L"HomeItem" : systems ? L"Firmware" : L"Settings"));
        switching = false;
        if (destination == L"settings" && current != destination && !savingSettings && !settingsDirty) {
            find<InfoBar>(prefs,L"Result").IsOpen(false);
            find<TextBox>(prefs,L"Storage").Text(storage);
            find<NumberBox>(prefs,L"DownloadThreads").Value(downloadThreads);
        }
        auto offset = record(destination);
        if (!systems) return show(welcome ? home : prefs,offset);
        withSettings([this,offset] {
            if (current != L"firmware") return;
            if (!firmware) firmware = firmwarePage(main,storage,[this](auto const& runtime) { create(runtime); },
                [this] { if (form) form->refresh(); });
            // Attach the populated list and start the frame slide in the same
            // UI turn so WinUI's item entrance runs alongside navigation.
            firmware->refresh(storage,[this,offset] {
                if (current == L"firmware") show(firmware->content(),offset);
            });
        });
    }

    bool back() {
        if (nav.DisplayMode() != NavigationViewDisplayMode::Expanded && nav.IsPaneOpen()) {
            nav.IsPaneOpen(false);
            return true;
        }
        if (history.empty()) return false;
        auto previous = history.back();
        history.pop_back();
        goingBack = true;
        navigate(previous);
        goingBack = false;
        return true;
    }

    void clearPreview() {
        if (auto it = sessions.find(subscribed); it != sessions.end()) it->second.subscribe(false);
        subscribed.clear();
        hasFrame = false;
        if (overview) find<Image>(overview,L"FrameImage").Source(nullptr);
        bitmap = nullptr;
    }

    void show(FrameworkElement const& content, float offset) {
        // Different instances share the same overview in the frame.
        if (offset) animateNavigation(frame,offset,0);
        if (frame.Content() == content) return;
        clearPreview();
        frame.Content(content);
        if (content == overview) describe();
    }

    void problem(hstring const& code) {
        if (!main) openMain();
        auto bar = find<InfoBar>(library,L"Problem");
        bar.Message(error(code));
        bar.IsOpen(true);
    }

    static hstring instanceDirectory(hstring const& data) {
        return hstring{std::filesystem::path(data.c_str()).parent_path().native()};
    }

    fire_and_forget openInstanceFolder(hstring id) {
        if (!records.contains(id) || removing.contains(id)) co_return;
        auto dir = instanceDirectory(records.at(id).GetNamedString(L"data"));
        try {
            auto folder = co_await Windows::Storage::StorageFolder::GetFolderFromPathAsync(dir);
            if (co_await Windows::System::Launcher::LaunchFolderAsync(folder)) co_return;
        } catch (hresult_error const&) {}
        if (main) problem(L"open_instance_folder");
    }

    MenuFlyout instanceMenu(hstring const& id) {
        MenuFlyout menu;
        MenuFlyoutItem open;
        AutomationProperties::SetAutomationId(open,L"OpenInstanceFolder");
        open.Text(tr(L"OpenInstanceFolder"));
        open.Icon(SymbolIcon(Symbol::Folder));
        open.Click([this,id](auto&&,auto&&) { openInstanceFolder(id); });
        menu.Items().Append(open);
        for (bool permanent : {false,true}) {
            MenuFlyoutItem action;
            AutomationProperties::SetAutomationId(action,permanent ? L"DeleteInstance" : L"RemoveInstance");
            action.Text(tr(permanent ? L"DeleteInstance" : L"RemoveInstance"));
            action.Icon(SymbolIcon(permanent ? Symbol::Delete : Symbol::Remove));
            action.Click([this,id,permanent](auto&&,auto&&) { confirmRemoval(id,permanent); });
            menu.Items().Append(action);
        }
        menu.Items().Append(MenuFlyoutSeparator());
        MenuFlyoutItem editItem;
        AutomationProperties::SetAutomationId(editItem,L"EditInstance");
        editItem.Text(tr(L"EditInstance"));
        editItem.Icon(SymbolIcon(Symbol::Edit));
        editItem.Click([this,id](auto&&,auto&&) {
            afterInvoke([this,id] { edit(id); });
        });
        menu.Items().Append(editItem);
        return menu;
    }

    fire_and_forget confirmRemoval(hstring id, bool permanent) {
        if (!records.contains(id) || removing.contains(id)) co_return;
        auto busy = [&] { return starting.contains(id) || sessions.contains(id) || editors.contains(id); };
        if (busy()) { problem(L"instance_open"); co_return; }
        auto obj = records.at(id);
        auto data = obj.GetNamedString(L"data");
        auto dir = instanceDirectory(data);
        auto title = tr(permanent ? L"DeleteInstance" : L"RemoveInstance");
        ContentDialog dialog;
        dialog.XamlRoot(library.XamlRoot());
        dialog.Title(box_value(title));
        auto name = obj.GetNamedString(L"name");
        dialog.Content(box_value(permanent ? format(L"DeletePrompt",{name,dir}) : format(L"RemovePrompt",{name,dir})));
        dialog.PrimaryButtonText(tr(permanent ? L"DeleteButton" : L"RemoveButton"));
        dialog.CloseButtonText(tr(L"CancelButton"));
        dialog.DefaultButton(ContentDialogButton::Close);
        try {
            if (co_await dialog.ShowAsync() != ContentDialogResult::Primary) co_return;
        } catch (...) { co_return; }
        if (!main || !records.contains(id)) co_return;
        if (busy()) { problem(L"instance_open"); co_return; }
        if (!removing.insert(id).second) co_return;
        auto req = op(permanent ? L"deleteInstance" : L"removeInstance");
        put(req,L"id",id);
        if (permanent) {
            put(req,L"data",data);
            put(req,L"dataKey",obj.GetNamedString(L"dataKey"));
        }
        apartment_context ui;
        co_await resume_background();
        auto result = call(req);
        co_await ui;
        removing.erase(id);
        if (!result.GetNamedBoolean(L"ok")) {
            if (main) problem(result.GetNamedString(L"error"));
            co_return;
        }
        removed.insert(id);
        records.erase(id);
        progress.erase(id);
        failures.erase(id);
        if (pendingSelection == id) pendingSelection.clear();
        if (selected == id) selected.clear();
        if (!main) co_return;
        if (current == id) navigate(L"home");
        std::erase(history,id);
        caption.IsBackButtonEnabled(!history.empty());
        if (auto it = items.find(id); it != items.end()) {
            uint32_t index{};
            switching = true;
            if (nav.MenuItems().IndexOf(it->second,index)) nav.MenuItems().RemoveAt(index);
            switching = false;
            items.erase(it);
        }
        auto bar = find<InfoBar>(library,L"Problem");
        if (result.HasKey(L"cleanupPath"))
            bar.Message(format(L"CleanupFailed",{result.GetNamedString(L"cleanupPath")}));
        bar.IsOpen(result.HasKey(L"cleanupPath"));
    }

    void apply(JsonObject const& snapshot) {
        storage = snapshot.GetNamedString(L"storage");
        downloadThreads = static_cast<unsigned>(snapshot.GetNamedNumber(L"downloadThreads",6));
        auto all = snapshot.GetNamedArray(L"instances");
        switching = true;
        for (auto const& v : all) {
            auto obj = v.GetObject();
            auto id = obj.GetNamedString(L"id");
            // A settings or editor save may return a pre-removal snapshot.
            if (removed.contains(id)) continue;
            auto data = guest(obj);
            auto previous = records.find(id);
            if (previous != records.end() && previous->second.GetNamedNumber(L"revision") > obj.GetNamedNumber(L"revision")) continue;
            auto changed = previous == records.end() ||
                previous->second.GetNamedNumber(L"revision") != obj.GetNamedNumber(L"revision");
            records.insert_or_assign(id,obj);
            if (!sessions.contains(id) && !starting.contains(id)) {
                wsm::Session session;
                if (session.reconnect(data)) sessions.emplace(id,std::move(session));
            }
            if (changed && sessions.contains(id)) sessions.at(id).rename(data.name);
            if (main) {
                auto [pos,added] = items.try_emplace(id);
                auto& item = pos->second;
                if (added) {
                    item.Tag(box_value(id));
                    item.ContextFlyout(instanceMenu(id));
                    item.Icon(view(L"InstanceIcon").as<PathIcon>());
                    nav.MenuItems().Append(item);
                }
                if (changed || added) item.Content(box_value(obj.GetNamedString(L"name")));
            }
        }
        switching = false;
        if (!main) return;
        find<NavigationViewItem>(library,L"Add").IsEnabled(true);
        find<NavigationViewItem>(library,L"Firmware").IsEnabled(true);
        find<NavigationViewItem>(library,L"Settings").IsEnabled(true);
        if (frame.Content() == overview) describe();
    }

    fire_and_forget refresh(wsm::LauncherCommand cmd) {
        loading = true;
        apartment_context ui;
        co_await resume_background();
        auto result = call(op(L"list"));
        co_await ui;
        loading = false;
        if (!main && !cmd.edit) co_return;
        if (!result.GetNamedBoolean(L"ok")) { problem(result.GetNamedString(L"error")); co_return; }
        if (main) find<InfoBar>(library,L"Problem").IsOpen(false);
        apply(result);
        if (cmd.edit && records.contains(hstring{cmd.id})) {
            edit(hstring{cmd.id});
            co_return;
        }
        if (!main) { openMain(); apply(result); }
        if (cmd.show && !cmd.id.empty() && items.contains(hstring{cmd.id})) select(hstring{cmd.id},true);
        else if (!frame.Content() && current.empty()) {
            auto id = result.GetNamedString(L"selected");
            if (items.contains(id)) select(id,false);
            else navigate(L"home");
        }
    }

    void select(hstring id, bool remember) {
        if (!items.contains(id)) return;
        if (id != selected) clearPreview();
        selected = id;
        auto offset = record(id);
        switching = true;
        nav.SelectedItem(items.at(id));
        switching = false;
        show(overview,offset);
        describe();
        if (remember) rememberSelection(id);
    }

    // Serialize selection commits so rapid A -> B -> A navigation cannot
    // leave the library pointing at an older async request.
    fire_and_forget rememberSelection(hstring id) {
        pendingSelection = id;
        if (selecting) co_return;
        selecting = true;
        apartment_context ui;
        while (!pendingSelection.empty()) {
            auto req = op(L"select");
            put(req,L"id",std::exchange(pendingSelection,{}));
            co_await resume_background();
            auto result = call(req);
            co_await ui;
            if (main && !result.GetNamedBoolean(L"ok")) problem(result.GetNamedString(L"error"));
        }
        selecting = false;
    }

    void describe() {
        if (!main || frame.Content() != overview || !records.contains(selected)) return;
        auto obj = records.at(selected);
        auto text = [&](auto key,hstring const& value) { find<TextBlock>(overview,key).Text(value); };
        text(L"Heading",obj.GetNamedString(L"name"));
        text(L"VersionValue",obj.GetNamedString(L"version"));
        text(L"PolicyValue",obj.GetNamedString(L"displayPolicy") == L"follow" ? tr(L"FollowLabel") :
            format(L"ManualLabel",{to_hstring(int(obj.GetNamedNumber(L"width"))),to_hstring(int(obj.GetNamedNumber(L"height")))}));
        auto scale = obj.GetNamedString(L"guestScale");
        text(L"ScaleValue",tr(scale == L"auto" ? L"ScaleAuto" : scale == L"2" ? L"ScaleTwo" : L"ScaleOne"));
        text(L"ViewValue",tr(obj.GetNamedString(L"view") == L"fit" ? L"FitLabel" : L"PixelsLabel"));
        text(L"DataPathValue",obj.GetNamedString(L"data"));
        auto live = sessions.contains(selected);
        auto boot = starting.contains(selected);
        auto failed = failures.contains(selected);
        auto primary = find<Button>(overview,L"Primary");
        primary.Content(box_value(tr(live || boot ? L"ShowGuest" : failed ? L"Restart" : L"Start")));
        primary.IsEnabled(!boot);
        text(L"Status",tr(live || boot ? L"Running" : L"Off"));
        auto preview = find<Button>(overview,L"Preview");
        preview.IsHitTestVisible(live);
        preview.IsTabStop(live);
        auto bar = find<InfoBar>(overview,L"Exit");
        bar.IsOpen(failed);
        if (failed) bar.Message(failures.at(selected));
    }

    void added(JsonObject const& snapshot) {
        removed.erase(snapshot.GetNamedString(L"selected"));
        apply(snapshot);
        if (!main) return;
        if (current == L"firmware" && firmware) firmware->refresh(storage);
        select(snapshot.GetNamedString(L"selected"),false);
    }

    void create(RuntimeRef const& prepared = {}) {
        afterInvoke([this,prepared] {
            if (form) return form->show(prepared);
            withSettings([this,prepared] {
                if (!form) {
                    RuntimeRef runtime;
                    if (records.contains(selected)) runtime = RuntimeRef::from(records.at(selected));
                    form = createWindow(main,storage,runtime,
                        [this](auto const& ref) { return !firmware || firmware->available(ref); },
                        [this](auto const& snapshot) { added(snapshot); },[this] { form.reset(); });
                }
                form->show(prepared);
            });
        });
    }

    fire_and_forget importInstance() {
        auto button = find<Button>(home,L"ImportInstance");
        auto bar = find<InfoBar>(library,L"ImportStatus");
        bar.IsOpen(false);
        hstring path;
        try { path = pickInstance(hwnd(main)); }
        catch (hresult_error const&) {
            bar.Severity(InfoBarSeverity::Error);
            bar.Message(error(L"instance_picker"));
            bar.IsOpen(true);
            co_return;
        }
        if (path.empty()) co_return;
        auto req = op(L"importInstance");
        put(req,L"path",path);
        button.IsEnabled(false);
        bar.Severity(InfoBarSeverity::Informational);
        bar.Message(tr(L"Importing"));
        bar.IsClosable(false);
        bar.IsOpen(true);
        auto origin = library;
        apartment_context ui;
        co_await resume_background();
        auto result = call(req);
        co_await ui;
        if (origin != library) {
            if (main && result.GetNamedBoolean(L"ok")) apply(result);
            co_return;
        }
        button.IsEnabled(true);
        bar.IsClosable(true);
        if (result.GetNamedBoolean(L"ok")) {
            bar.IsOpen(false);
            added(result);
        } else {
            bar.Severity(InfoBarSeverity::Error);
            bar.Message(error(result.GetNamedString(L"error")));
        }
    }

    void edit(hstring id) {
        if (!records.contains(id) || removing.contains(id)) return;
        if (auto it = editors.find(id); it != editors.end()) { activate(it->second); return; }
        auto editor = editInstance(main,records.at(id),[this](auto const& snapshot) { apply(snapshot); },
            [this,id] { editors.erase(id); });
        editors.emplace(id,editor);
    }

    // New forms and catalog queries need the validated directory, even if
    // the user invoked them before the debounce timer fired.
    void withSettings(std::function<void()> action) {
        if (settingsDirty) saveSettings();
        if (savingSettings) settingsWaiters.push_back(std::move(action));
        else action();
    }

    fire_and_forget saveSettings() {
        settingsDelay.Stop();
        if (savingSettings || !settingsDirty) co_return;
        savingSettings = true;
        apartment_context ui;
        // Serialize writes and re-read the controls if another edit became due
        // while the store was validating the directory.
        while (settingsDirty && !settingsDelay.IsEnabled()) {
            settingsDirty = false;
            auto directory = find<TextBox>(prefs,L"Storage").Text();
            auto count = find<NumberBox>(prefs,L"DownloadThreads").Value();
            if (directory == storage && count == downloadThreads) break;
            hstring failure;
            if (!std::isfinite(count) || count != std::floor(count) || count < 1 || count > 16) {
                failure = L"invalid_threads";
            } else {
                auto req = op(L"settings");
                req.SetNamedValue(L"downloadThreads",JsonValue::CreateNumberValue(count));
                put(req,L"storage",directory);
                co_await resume_background();
                auto result = call(req);
                co_await ui;
                if (result.GetNamedBoolean(L"ok")) apply(result);
                else failure = result.GetNamedString(L"error");
            }
            if (!failure.empty() && !settingsDirty) {
                auto bar = find<InfoBar>(prefs,L"Result");
                bar.Message(error(failure));
                bar.IsOpen(true);
            }
        }
        savingSettings = false;
        if (settingsDirty) co_return;
        auto waiters = std::exchange(settingsWaiters,{});
        auto action = std::exchange(closeAfterSave,CloseAction::None);
        if (action != CloseAction::None) closeMain(action);
        else for (auto& action : waiters) action();
    }

    fire_and_forget start(hstring id) {
        if (!records.contains(id) || removing.contains(id)) co_return;
        if (sessions.contains(id)) { sessions.at(id).activate(); co_return; }
        if (!starting.insert(id).second) co_return;
        failures.erase(id);
        describe();
        apartment_context ui;
        co_await resume_background();
        auto req = op(L"launch");
        put(req,L"id",id);
        auto result = call(req);
        wsm::Session session;
        hstring code;
        if (result.GetNamedBoolean(L"ok")) {
            try {
                auto data = guest(result.GetNamedObject(L"instance"));
                if (!session.reconnect(data)) {
                    wsm::preflight(false);
                    session.start(data);
                }
            } catch (std::runtime_error const& e) { code = to_hstring(e.what()); }
              catch (...) { code = L"launch_failed"; }
        } else code = result.GetNamedString(L"error");
        co_await ui;
        starting.erase(id);
        if (code.empty()) {
            auto& live = sessions.insert_or_assign(id,std::move(session)).first->second;
            live.rename(std::wstring{records.at(id).GetNamedString(L"name")});
            live.activate();
        } else failures[id] = error(code);
        describe();
    }

    void tick() {
        if (!loading) {
            auto cmd = inbox.poll();
            if (cmd.show) handleCommand(cmd);
        }
        for (auto it = sessions.begin(); it != sessions.end();) {
            auto code = it->second.exitCode();
            if (!code) {
                it->second.hasWindow();
                ++it;
                continue;
            }
            if (it->first == subscribed) clearPreview();
            if (*code) {
                switch (*code) {
                case 2: break; // Explicitly confirmed by the user.
                case 3: failures[it->first] = error(L"guest_config"); break;
                case 4: failures[it->first] = error(L"data_unavailable"); break;
                case 5: failures[it->first] = error(L"display_failed"); break;
                default: failures[it->first] = error(L"session_failed");
                }
            }
            progress.erase(it->first);
            it = sessions.erase(it);
            describe();
        }
        updateTray();
        if (!main || background || frame.Content() != overview || !sessions.contains(selected) || locked || IsIconic(hwnd(main))) {
            if (!subscribed.empty()) clearPreview();
            return;
        }
        auto& session = sessions.at(selected);
        if (auto state = session.progress()) progress[selected] = *state;
        if (!loading && !selecting && GetTickCount64() >= retryAfter &&
            progress[selected].revision > uint64_t(records.at(selected).GetNamedNumber(L"revision"))) {
            retryAfter = GetTickCount64() + 2000;
            refresh({});
        }
        if (subscribed != selected) {
            clearPreview();
            subscribed = selected;
            hasFrame = false;
            bitmap = WriteableBitmap(wsm::previewWidth,wsm::previewHeight);
            session.subscribe(true);
            describe();
        }
        auto buffer = bitmap.PixelBuffer();
        if (session.preview({buffer.data(),buffer.Length()})) {
            bitmap.Invalidate();
            if (!hasFrame) {
                find<Image>(overview,L"FrameImage").Source(bitmap);
                hasFrame = true;
            }
        }
    }
};
}

void winrt::Wsm::implementation::App::OnLaunched(Microsoft::UI::Xaml::LaunchActivatedEventArgs const&) {
    auto app = std::make_shared<Launcher>();
    controller = app;
    app->run();
}
