#include "Details.h"
#include <winrt/Microsoft.UI.Xaml.Automation.h>
#include <winrt/Microsoft.UI.Xaml.Controls.Primitives.h>
#include <winrt/Microsoft.UI.Xaml.Documents.h>
#include <filesystem>
#include <format>
#include <cmath>

namespace ui {
namespace fs = std::filesystem;

hstring gibibytes(uint64_t bytes) {
    return hstring{std::format(L"{:.2f}", bytes / 1073741824.0)};
}

namespace {
struct Editor : std::enable_shared_from_this<Editor> {
    Window window;
    FrameworkElement root = view(L"Details");
    NavigationView nav = find<NavigationView>(root, L"DetailNav");
    InfoBar validation = find<InfoBar>(root, L"Validation");
    TextBox name = find<TextBox>(root, L"Name");
    ComboBox policy = find<ComboBox>(root, L"Policy");
    ComboBox scale = find<ComboBox>(root, L"Scale");
    ComboBox fit = find<ComboBox>(root, L"View");
    CheckBox exclusiveKeyboard = find<CheckBox>(root, L"ExclusiveKeyboard");
    NumberBox width = find<NumberBox>(root, L"Width");
    NumberBox height = find<NumberBox>(root, L"Height");
    JsonObject base;
    Saved saved;
    Closed closed;
    uint32_t section{};
    bool saving{}, confirming{}, done{};

    void showPage(NavigationViewItem const& selected) {
        // Keep every page in the same visual tree so changing sections preserves the draft.
        uint32_t next{};
        if (!nav.MenuItems().IndexOf(selected, next) || next == section) return;
        auto page = [&](hstring const& tab, hstring const& body) {
            bool active = selected == find<NavigationViewItem>(root, tab);
            auto scroll = find<ScrollViewer>(root, body);
            scroll.Visibility(active ? Visibility::Visible : Visibility::Collapsed);
            if (active) animateNavigation(scroll.Content().as<UIElement>(), 0, next > section ? 20.0f : -20.0f);
        };
        page(L"GeneralTab", L"GeneralPage");
        page(L"DisplayTab", L"DisplayPage");
        page(L"InputTab", L"InputPage");
        page(L"DataTab", L"DataPage");
        section = next;
    }

    void folderMenu(hstring const& name, hstring const& path) {
        MenuFlyout menu;
        MenuFlyoutItem open;
        Automation::AutomationProperties::SetAutomationId(open, L"Open" + name + L"Folder");
        open.Text(tr(L"OpenFolder"));
        open.Icon(SymbolIcon(Symbol::Folder));
        open.Click([weak = weak_from_this(), path](auto&&, auto&&) {
            if (auto e = weak.lock(); e && !e->done) e->openLocation(path);
        });
        menu.Items().Append(open);
        find<FrameworkElement>(root, name + L"Card").ContextFlyout(menu);
        // Selectable text has its own context menu, so share the card's menu with it.
        auto field = find<TextBlock>(root, name);
        field.Text(path);
        field.ContextFlyout(menu);
    }

    fire_and_forget openLocation(hstring path) {
        auto keep = shared_from_this();
        if (validation.Message() == error(L"open_folder")) validation.IsOpen(false);
        if (!(co_await openFolder(path)) && !done) invalid(L"open_folder");
    }

    void show(Window const& launcher, JsonObject const& instance) {
        base = instance;
        name.Text(base.GetNamedString(L"name"));
        auto version = base.GetNamedString(L"version");
        find<TextBlock>(root, L"Build").Text(format(L"CurrentVersion", {version, base.GetNamedString(L"build")}));
        folderMenu(L"Runtime", base.GetNamedString(L"runtime"));
        folderMenu(L"Data", base.GetNamedString(L"data"));
        auto dataMenu = find<Grid>(root, L"DataCard").ContextFlyout();
        find<TextBlock>(root, L"Usage").ContextFlyout(dataMenu);
        find<TextBlock>(root, L"UsageStatus").ContextFlyout(dataMenu);
        auto dimensions = find<Grid>(root, L"Dimensions");
        policy.SelectionChanged([dimensions](auto const& sender, auto&&) {
            dimensions.Visibility(sender.template as<ComboBox>().SelectedIndex() ? Visibility::Visible : Visibility::Collapsed);
        });
        policy.SelectedIndex(base.GetNamedString(L"displayPolicy") == L"manual");
        width.Value(base.GetNamedNumber(L"width"));
        height.Value(base.GetNamedNumber(L"height"));
        auto s = base.GetNamedString(L"guestScale");
        scale.SelectedIndex(s == L"2" ? 2 : s == L"1" ? 1 : 0);
        fit.SelectedIndex(base.GetNamedString(L"view") == L"pixels");
        exclusiveKeyboard.IsChecked(base.GetNamedBoolean(L"exclusiveKeyboard", true));
        centerWindow(window, launcher, 810, 600);
        // Start expanded so Auto doesn't animate from a zero-width layout on first show.
        nav.Loaded([](auto const& sender, auto&&) {
            sender.template as<NavigationView>().PaneDisplayMode(NavigationViewPaneDisplayMode::Auto);
        });
        auto caption = windowFrame(window, root, format(L"EditTitle", {name.Text()}));
        // Initialize the check glyph while the input page is still collapsed.
        exclusiveKeyboard.ApplyTemplate();
        auto self = shared_from_this();
        auto weak = weak_from_this();
        caption.IsPaneToggleButtonVisible(true);
        caption.PaneToggleRequested([weak](auto&&, auto&&) {
            if (auto e = weak.lock()) e->nav.IsPaneOpen(!e->nav.IsPaneOpen());
        });
        nav.SelectionChanged([weak](auto&&, auto const& args) {
            if (auto e = weak.lock(); e && !e->done && args.SelectedItem())
                e->showPage(args.SelectedItem().template as<NavigationViewItem>());
        });
        nav.SelectedItem(find<NavigationViewItem>(root, L"GeneralTab"));
        find<Button>(root, L"Save").Click([weak](auto&&, auto&&) { if (auto e = weak.lock()) e->save(); });
        find<Button>(root, L"Cancel").Click([weak](auto&&, auto&&) { if (auto e = weak.lock()) e->finish(); });
        // The window owns the draft until it actually closes, even with the launcher closed.
        window.Closed([self](auto const& sender, auto const& args) {
            if (!self->done && (self->saving || self->dirty())) {
                args.Handled(true);
                if (!self->saving && !self->confirming) self->confirm();
                return;
            }
            self->done = true;
            self->closed();
            self->root = nullptr;
            self->window = nullptr;
        });
        activate(window);
        usage();
    }

    void finish() {
        if (saving || done) return;
        done = true;
        window.Close();
    }

    hstring policyValue() const { return policy.SelectedIndex() ? L"manual" : L"follow"; }
    hstring scaleValue() const { return scale.SelectedIndex() == 2 ? L"2" : scale.SelectedIndex() == 1 ? L"1" : L"auto"; }
    hstring viewValue() const { return fit.SelectedIndex() ? L"pixels" : L"fit"; }

    bool dirty() const {
        return name.Text() != base.GetNamedString(L"name") || policyValue() != base.GetNamedString(L"displayPolicy")
            || scaleValue() != base.GetNamedString(L"guestScale") || viewValue() != base.GetNamedString(L"view")
            || exclusiveKeyboard.IsChecked().Value() != base.GetNamedBoolean(L"exclusiveKeyboard", true)
            || width.Value() != base.GetNamedNumber(L"width") || height.Value() != base.GetNamedNumber(L"height");
    }

    fire_and_forget confirm() {
        auto keep = shared_from_this();
        confirming = true;
        ContentDialog dialog;
        dialog.XamlRoot(root.XamlRoot());
        dialog.Title(box_value(format(L"Unsaved", {base.GetNamedString(L"name")})));
        dialog.PrimaryButtonText(tr(L"SaveButton"));
        dialog.SecondaryButtonText(tr(L"Discard"));
        dialog.CloseButtonText(tr(L"CancelButton"));
        dialog.DefaultButton(ContentDialogButton::Primary);
        auto choice = co_await dialog.ShowAsync();
        confirming = false;
        if (choice == ContentDialogResult::Primary) save();
        if (choice == ContentDialogResult::Secondary) finish();
    }

    void focusField(hstring const& tab, Control const& field) {
        nav.SelectedItem(find<NavigationViewItem>(root, tab));
        if (nav.DisplayMode() != NavigationViewDisplayMode::Expanded) nav.IsPaneOpen(false);
        root.UpdateLayout();
        field.Focus(FocusState::Programmatic);
    }

    static bool wholeNumber(NumberBox const& box) {
        auto value = box.Value();
        return std::isfinite(value) && value == std::floor(value);
    }

    void invalid(hstring const& code) {
        validation.Message(error(code));
        validation.IsOpen(true);
        if (code == L"invalid_name") focusField(L"GeneralTab", name);
        if (code == L"invalid_display") {
            auto factor = scale.SelectedIndex() == 2 ? 2 : 1;
            auto invalidSize = [factor](NumberBox const& box) {
                return !wholeNumber(box) || box.Value() < box.Minimum() || box.Value() * factor > box.Maximum();
            };
            if (!policy.SelectedIndex()) focusField(L"DisplayTab", policy);
            else if (invalidSize(width)) focusField(L"DisplayTab", width);
            else if (invalidSize(height)) focusField(L"DisplayTab", height);
            else focusField(L"DisplayTab", scale);
        }
    }

    fire_and_forget save() {
        if (saving || done) co_return;
        auto keep = shared_from_this();
        if (!dirty()) { finish(); co_return; }
        if (policy.SelectedIndex() && (!wholeNumber(width) || !wholeNumber(height))) {
            invalid(L"invalid_display");
            co_return;
        }
        auto req = op(L"rename");
        req.SetNamedValue(L"base", base);
        req.SetNamedValue(L"revision", base.GetNamedValue(L"revision"));
        put(req,L"id",base.GetNamedString(L"id"));
        put(req,L"name",name.Text());
        put(req,L"displayPolicy",policyValue());
        put(req,L"guestScale",scaleValue());
        put(req,L"view",viewValue());
        req.SetNamedValue(L"exclusiveKeyboard", JsonValue::CreateBooleanValue(exclusiveKeyboard.IsChecked().Value()));
        // An incomplete manual value must not block saving after switching back to follow mode.
        if (wholeNumber(width)) req.SetNamedValue(L"width", JsonValue::CreateNumberValue(width.Value()));
        if (wholeNumber(height)) req.SetNamedValue(L"height", JsonValue::CreateNumberValue(height.Value()));
        saving = true;
        root.IsHitTestVisible(false);
        apartment_context ui;
        co_await resume_background();
        auto result = call(req);
        co_await ui;
        saving = false;
        root.IsHitTestVisible(true);
        if (!result.GetNamedBoolean(L"ok")) {
            invalid(result.GetNamedString(L"error"));
            co_return;
        }
        saved(result);
        finish();
    }

    fire_and_forget usage() {
        auto keep = shared_from_this();
        auto dir = fs::path{base.GetNamedString(L"data").c_str()};
        apartment_context ui;
        co_await resume_background();
        uint64_t bytes{};
        std::error_code ec;
        // Never follow directory junctions into another volume.
        for (fs::recursive_directory_iterator it(dir,ec), end; !ec && it != end; it.increment(ec)) {
            auto attrs = GetFileAttributesW(it->path().c_str());
            if (attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_REPARSE_POINT)) {
                it.disable_recursion_pending();
            } else if (!(attrs & FILE_ATTRIBUTE_DIRECTORY)) {
                bytes += it->file_size(ec);
            }
        }
        co_await ui;
        if (done) co_return;
        auto status = find<TextBlock>(root, L"UsageStatus");
        if (ec) {
            status.Text(error(L"data_unavailable"));
            co_return;
        }
        find<Documents::Run>(root, L"UsageValue").Text(gibibytes(bytes));
        status.Visibility(Visibility::Collapsed);
        find<StackPanel>(root, L"UsagePanel").Visibility(Visibility::Visible);
    }
};

} // namespace

Window editInstance(Window const& launcher, JsonObject const& instance, Saved saved, Closed closed) {
    auto e = std::make_shared<Editor>();
    e->saved = std::move(saved);
    e->closed = std::move(closed);
    e->show(launcher, instance);
    return e->window;
}
}
