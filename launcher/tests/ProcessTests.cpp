// Build alongside Process.cpp in an empty test directory as Wsm.Launcher.exe.
// Copies of this fixture play both child roles. No firmware or visible windows.
#include "../SessionChannel.h"

#include <algorithm>
#include <filesystem>
#include <fstream>
#include <future>
#include <iostream>
#include <stdexcept>
#include <vector>

namespace fs = std::filesystem;

static void check(bool value) {
    if (!value) throw std::runtime_error("process test failed");
}

static std::wstring dataKey(fs::path const& path) {
    auto dir = CreateFileW(path.c_str(), FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE,
                           nullptr, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, nullptr);
    check(dir != INVALID_HANDLE_VALUE);
    BY_HANDLE_FILE_INFORMATION info{};
    check(GetFileInformationByHandle(dir, &info) != 0);
    CloseHandle(dir);
    wchar_t key[25]{};
    swprintf_s(key, L"%08lx%08lx%08lx", info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow);
    return key;
}

static std::wstring env(wchar_t const* key) {
    std::wstring result(32768, L'\0');
    result.resize(GetEnvironmentVariableW(key, result.data(), static_cast<DWORD>(result.size())));
    return result;
}

static void eventually(auto test) {
    auto deadline = GetTickCount64() + 3000;
    while (!test()) {
        check(GetTickCount64() < deadline);
        Sleep(5);
    }
}

static int store() {
    std::string json;
    std::getline(std::cin, json);
    check(env(L"WSM_SESSION").empty());
    std::cout << "{\"stag" << std::flush;
    std::cout << "e\":\"verify\"}\n" << json << "\n";
    return 0;
}

static int guest() {
    check(env(L"WSM_SESSION").empty() && env(L"WSM_CAPTURE_FRAMES_DIR").empty());
    check(env(L"WSM_GRAPHICS_SERVICES") == L"tiered");
    check(env(L"WSM_DESKTOP_TITLE") == L"同名");
    auto id = env(L"WSM_INSTANCE_ID");
    auto dir = fs::path(env(L"WSM_DATA_DIR")).parent_path();
    check(env(L"WSM_DATA_KEY") == dataKey(dir / L"Data"));
    check(dir.filename() == id);
    check(env(L"WSM_GRAPHICS_CACHE") ==
          (dir / L"Cache" / std::wstring(64, L'0') / L"graphics-v1.pcs").wstring());
    wsm::GuestChannel channel;
    channel.progress({.revision = 17, .presented = true});
    auto window = CreateWindowW(L"STATIC", nullptr, WS_POPUP, 0, 0, 1, 1, nullptr, nullptr, nullptr, nullptr);
    channel.attach(window);
    auto deadline = GetTickCount64() + 15000;
    std::vector<uint8_t> pixels(wsm::previewBytes, static_cast<uint8_t>(id.front()));
    check(!channel.publish(pixels));
    bool presented = true;
    while (GetTickCount64() < deadline) {
        auto cmd = channel.poll();
        if (cmd.refresh && (cmd.name == L"reset" || cmd.name == L"ready")) {
            presented = cmd.name == L"ready";
            channel.progress({.revision = 17, .presented = presented});
        }
        if (cmd.refresh && cmd.name == L"改名") check(wsm::openLauncher(true));
        if (cmd.activate) check(wsm::openLauncher(false));
        if (presented && cmd.preview && cmd.forceFrame) channel.publish(pixels);
        if (cmd.refresh && cmd.name == L"close") {
            DestroyWindow(window);
            return 0;
        }
        Sleep(5);
    }
    return 2;
}

static void test(fs::path const& exe) {
    auto dir = exe.parent_path();
    for (auto file : {L"Wsm.Guest.exe", L"wsm-launcher-store.exe"})
        fs::copy_file(exe, dir / file); // refuse to replace existing binaries
    for (auto file : {L"wsm_host.dll", L"wsm.exe", L"wsm_reims.dll",
            L"GPUBundles\\reims-graphics.bundle\\Contents\\Info.plist",
            L"GPUBundles\\reims-graphics.bundle\\Contents\\MacOS\\reims-graphics",
            L"GPUBundles\\reims-graphics.bundle\\Contents\\Resources\\wire-version-3"}) {
        check(!fs::exists(dir / file));
        fs::create_directories((dir / file).parent_path());
        std::ofstream(dir / file) << 'x';
    }
    SetEnvironmentVariableW(L"wSm_sEsSiOn", L"ignored");
    SetEnvironmentVariableW(L"WSM_CAPTURE_FRAMES_DIR", L"ignored");
    auto query = [] {
        auto json = "{\"ok\":true,\"name\":\"" + std::string(25000, 'x') + "\"}";
        int stages = 0;
        check(wsm::request(json, [&](auto const& stage) {
            check(stage == "{\"stage\":\"verify\"}");
            ++stages;
        }) == json && stages == 1);
    };
    auto other = std::async(std::launch::async, query);
    query();
    other.get();
    check(env(L"WSM_SESSION") == L"ignored");

    wsm::LauncherChannel inbox;
    check(inbox.primary() && inbox.poll().show && !inbox.poll().show);
    auto instance = [&](wchar_t first) {
        auto id = std::wstring(32, first);
        auto data = dir / L"测试 data" / id / L"Data";
        fs::create_directories(data);
        return wsm::Guest{id, L"同名", std::wstring(64, L'0'), dir.wstring(), data.wstring(), dataKey(data)};
    };
    auto a = instance(L'a'), b = instance(L'b');
    auto receive = [&](auto const& id, bool edit) {
        eventually([&] {
            auto msg = inbox.poll();
            if (!msg.show) return false;
            check(msg.id == id && msg.edit == edit);
            return true;
        });
    };
    auto preview = [](wsm::Session& session, char value, bool keep = false) {
        std::vector<uint8_t> frame(wsm::previewBytes);
        session.subscribe(true);
        check(!session.preview(std::span(frame).first(15)));
        eventually([&] { return session.preview(frame); });
        check(std::all_of(frame.begin(), frame.end(), [&](auto x) { return x == value; }));
        check(!session.preview(frame));
        if (keep) return;
        session.subscribe(false);
        check(!session.preview(frame));
    };
    wsm::Session one, two;
    fs::rename(a.data, a.data + L".offline");
    fs::create_directory(a.data);
    bool refused = false;
    try { one.start(a); }
    catch (std::runtime_error const& e) { refused = std::string_view(e.what()) == "data_unavailable"; }
    check(refused && fs::is_empty(a.data));
    fs::remove(a.data);
    fs::rename(a.data + L".offline", a.data);
    check(!one.reconnect(a));
    one.start(a);
    two.start(b);
    eventually([&] { return one.hasWindow() && two.hasWindow(); });
    eventually([&] {
        auto status = one.progress();
        return status && status->revision == 17 && status->presented;
    });
    preview(one, 'a');
    preview(two, 'b');
    preview(one, 'a', true); // a new lease must retransmit the unchanged frame
    one.rename(L"reset");
    preview(one, 0, true); // clear the previous boot without reconnecting
    one.rename(L"ready");
    preview(one, 'a');
    one.rename(L"改名");
    receive(a.id, true);
    check(two.activate());
    receive(b.id, false);
    one = {};
    eventually([&] { return one.reconnect(a); });
    preview(one, 'a');
    wsm::Session duplicate;
    duplicate.start(a);
    receive(a.id, false);
    one.rename(L"close");
    eventually([&] { return one.exitCode() == 0u && duplicate.exitCode() == 0u; });
    check(!one.hasWindow() && !one.activate());
    preview(two, 'b');
    one.start(a);
    preview(one, 'a');
    one.rename(L"close");
    two.rename(L"close");
    eventually([&] { return one.exitCode() == 0u && two.exitCode() == 0u; });
}

int wmain() try {
    wchar_t path[MAX_PATH]{};
    check(GetModuleFileNameW(nullptr, path, MAX_PATH) < MAX_PATH);
    auto exe = fs::path(path);
    if (exe.filename() == L"wsm-launcher-store.exe") return store();
    if (exe.filename() == L"Wsm.Guest.exe") return guest();
    check(exe.filename() == L"Wsm.Launcher.exe");
    test(exe);
    std::cout << "Launcher process tests passed\n";
    return 0;
} catch (std::exception const& e) {
    std::cerr << e.what() << " (Win32 " << GetLastError() << ")\n";
    return 1;
}
