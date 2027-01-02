// Compile with Process.cpp as wsm-launcher-store.exe in a private copy of the
// WinUI payload. Use only with GuestHost.cpp built there as wsm_host.dll.
#include "../SessionChannel.h"
#include "../GuestKeyboard.h"
#include <filesystem>
#include <fstream>
#include <iostream>
#include <random>
#include <vector>

namespace fs = std::filesystem;

static bool keyboardShortcuts() {
    using Action = wsm::GuestKeys::Action;
    static_assert(wsm::keyScan(DIK_LWIN) == 0x015b0000);
    static_assert(wsm::keyScan(DIK_RWIN) == 0x015c0000);
    static_assert(wsm::keyScan(DIK_C) == 0x002e0000);
    wsm::GuestKeys keys;
    for (auto key : {DIK_LWIN, DIK_C, DIK_RWIN}) {
        if (keys.update(key, true) != Action::Forward || keys.update(key, false) != Action::Forward)
            return false;
    }
    return keys.update(DIK_F11, true) == Action::Fullscreen &&
           keys.update(DIK_F11, true) == Action::Ignore &&
           keys.update(DIK_F11, false) == Action::Ignore &&
           keys.update(DIK_F10, true) == Action::Menu &&
           keys.update(DIK_RCONTROL, true) == Action::Forward &&
           keys.update(DIK_LMENU, true) == Action::ToggleInput &&
           keys.update(DIK_LMENU, true) == Action::Ignore &&
           keys.update(DIK_RCONTROL, false) == Action::Forward &&
           keys.update(DIK_LCONTROL, true) == Action::ToggleInput;
}

static int snapshot() {
    std::string request;
    std::getline(std::cin, request);
    if (request != R"({"op":"list"})") return 1;
    std::string id, name;
    std::ifstream("fixture.txt") >> id >> name;
    std::cout << R"({"ok":true,"instances":[{"id":")" << id << R"(","name":")" << name
              << R"(","displayPolicy":"manual","width":1280,"height":720,"guestScale":"2","view":"fit","build":"test","revision":1}]})"
              << '\n';
    return 0;
}

static HWND guestWindow(DWORD pid) {
    HWND hwnd = nullptr;
    while ((hwnd = FindWindowExW(nullptr, hwnd, nullptr, nullptr))) {
        DWORD owner{};
        if (GetWindowThreadProcessId(hwnd, &owner) && owner == pid && GetPropW(hwnd, L"Wsm.Guest")) return hwnd;
    }
    return nullptr;
}

static int run(bool failure) {
    if (!keyboardShortcuts()) return 14;
    std::random_device random;
    std::wstring id(32, L'0');
    for (auto& c : id) c = L"0123456789abcdef"[random() & 15];
    auto dir = fs::current_path();
    // Refuse an actual installation. The test has no runtime or guest worker.
    if (fs::exists(dir / L"wsm.exe") || fs::exists(dir / L"Wsm.Launcher.exe") ||
        !fs::exists(dir / L"GuestHost.obj") || fs::exists(dir / L"fixture.txt")) return 10;
    auto data = dir / id / L"Data";
    fs::create_directories(data);
    auto writeName = [&](char const* name) {
        std::wofstream("fixture.txt") << id << ' ' << name;
    };
    writeName("Studio");
    SetEnvironmentVariableW(L"WSM_INSTANCE_ID", id.c_str());
    SetEnvironmentVariableW(L"WSM_DATA_DIR", data.c_str());
    SetEnvironmentVariableW(L"WSM_DESKTOP_TITLE", L"Studio");
    SetEnvironmentVariableW(L"WSM_FIXTURE_FAILURE", failure ? L"1" : nullptr);
    auto desktopName = L"WSMFixture" + id;
    auto desktop = CreateDesktopW(desktopName.c_str(), nullptr, nullptr, 0, GENERIC_ALL, nullptr);
    if (!desktop || !SetThreadDesktop(desktop)) return 11;
    auto done = CreateEventW(nullptr, TRUE, FALSE, (L"Local\\GuestFixture." + id).c_str());
    STARTUPINFOW startup{};
    startup.cb = sizeof(startup);
    startup.lpDesktop = desktopName.data();
    PROCESS_INFORMATION process{};
    if (!done || !CreateProcessW((dir / L"Wsm.Guest.exe").c_str(), nullptr, nullptr, nullptr,
                                 FALSE, CREATE_NO_WINDOW, nullptr, dir.c_str(), &startup, &process)) return 12;
    CloseHandle(process.hThread);
    wsm::Guest instance{id, L"Studio", {}, {}, data.wstring(), {}};
    wsm::Session session;
    std::vector<uint8_t> frame(wsm::previewBytes);
    bool connected{}, rendered{}, renamed{}, minimized{}, restored{}, saved{}, observed{};
    auto deadline = GetTickCount64() + 20000;
    while (GetTickCount64() < deadline && WaitForSingleObject(process.hProcess, 25) == WAIT_TIMEOUT) {
        if (!connected) {
            if (!session.reconnect(instance)) continue;
            connected = true;
            session.subscribe(true);
        }
        if (!session.hasWindow()) continue;
        HWND window = guestWindow(process.dwProcessId);
        if (!window) continue;
        if (auto state = session.progress())
            observed |= state->revision == 1 && state->presented;
        if (!rendered && session.preview(frame)) {
            auto i = frame.size() - 4;
            rendered = frame[0] == 0 && frame[1] == 0 && frame[i] == (wsm::previewWidth - 1) % 256 &&
                       frame[i + 1] == (wsm::previewHeight - 1) % 256 && frame[i + 2] == 75 && frame[i + 3] == 255;
            if (!rendered) break;
            writeName("Renamed");
            session.rename(L"Renamed");
            ShowWindowAsync(window, SW_MINIMIZE);
        }
        if (rendered && IsIconic(window)) {
            minimized = true;
            session.activate();
        }
        wchar_t title[50]{};
        GetWindowTextW(window, title, 50);
        renamed = !wcscmp(title, L"Renamed");
        restored = minimized && !IsIconic(window);
        saved = fs::exists(data.parent_path() / L"window.json");
        if (renamed && restored && saved && observed) break;
    }
    SetEvent(done);
    WaitForSingleObject(process.hProcess, 5000);
    DWORD code{};
    GetExitCodeProcess(process.hProcess, &code);
    std::ifstream file(data.parent_path() / L"Logs" / L"latest.json");
    std::string log;
    std::getline(file, log);
    bool recorded = log.find(R"("elapsedMs":)") != std::string::npos &&
                    log.find(R"("firstFrameMs":)") != std::string::npos &&
                    log.find(R"("width":2560,"height":1440,"scale":2)") != std::string::npos &&
                    log.find(R"("setup")") == std::string::npos &&
                    log.find(R"("exit")") == std::string::npos &&
                    log.find("Renamed") == std::string::npos;
    std::cout << "connected=" << connected << " rendered=" << rendered << " renamed=" << renamed
              << " restored=" << restored << " saved=" << saved << " presented=" << observed
              << " log=" << recorded << " exit=" << code << '\n';
    CloseHandle(done);
    CloseHandle(process.hProcess);
    // Code 4 means the volume cannot be trusted. Do not write final status to it.
    return connected && rendered && renamed && restored && saved && observed && (failure || recorded)
        && code == (failure ? 4u : 0u) ? 0 : 13;
}

int wmain(int argc, wchar_t** argv) {
    if (argc == 2 && !wcscmp(argv[1], L"--test")) return run(false);
    if (argc == 2 && !wcscmp(argv[1], L"--test-failure")) return run(true);
    return snapshot();
}
