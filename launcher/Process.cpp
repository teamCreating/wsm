#include "SessionChannel.h"
#include "Preflight.h"

#include <aclapi.h>
#include <sddl.h>
#include <shellapi.h>
#include <algorithm>
#include <array>
#include <filesystem>
#include <stdexcept>
#include <vector>

namespace wsm {
namespace {
namespace fs = std::filesystem;

struct Close {
    void operator()(HANDLE h) const noexcept { CloseHandle(h); }
};
using Handle = std::unique_ptr<void, Close>;
using Local = std::unique_ptr<void, decltype(&LocalFree)>;

[[noreturn]] void fail(char const* code = "launch_failed") { throw std::runtime_error(code); }

fs::path const& folder() {
    static auto const dir = [] {
        std::wstring path(32768, L'\0');
        auto count = GetModuleFileNameW(nullptr, path.data(), static_cast<DWORD>(path.size()));
        if (!count || count >= path.size()) fail();
        path.resize(count);
        return fs::path(path).parent_path();
    }();
    return dir;
}

bool validId(std::wstring const& id, size_t length = 32) noexcept {
    return id.size() == length && id.find_first_not_of(L"0123456789abcdef") == id.npos;
}

std::wstring instanceId() {
    wchar_t value[33]{};
    if (GetEnvironmentVariableW(L"WSM_INSTANCE_ID", value, 33) != 32 || !validId(value)) fail();
    return value;
}

// Keep Data pinned across CreateProcess. The host repeats the identity check
// before acquiring its volume lock and retains its own handle for the boot.
Handle pinData(Guest const& guest) {
    auto raw = CreateFileW(guest.data.c_str(), FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY,
        FILE_SHARE_READ | FILE_SHARE_WRITE, nullptr, OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, nullptr);
    if (raw == INVALID_HANDLE_VALUE) fail("data_unavailable");
    Handle dir(raw);
    BY_HANDLE_FILE_INFORMATION info{};
    if (!GetFileInformationByHandle(raw, &info) ||
        !(info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
        (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT)) fail("data_unavailable");
    wchar_t key[25]{};
    swprintf_s(key, L"%08lx%08lx%08lx", info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow);
    if (guest.dataKey != key) fail("data_unavailable");
    return dir;
}

// Build a fresh double-NUL-terminated block. Keep Windows drive variables and
// strip inherited session tokens, handles, capture and trace settings.
std::vector<wchar_t> environment(Guest const* guest) {
    std::unique_ptr<wchar_t, decltype(&FreeEnvironmentStringsW)> inherited(
        GetEnvironmentStringsW(), FreeEnvironmentStringsW);
    if (!inherited) fail();
    std::vector<std::wstring> vars;
    for (auto p = inherited.get(); *p; p += wcslen(p) + 1) {
        if (_wcsnicmp(p, L"WSM_", 4) != 0) vars.emplace_back(p);
    }
    if (guest) {
        auto cache = fs::path(guest->data).parent_path() / L"Cache" / guest->runtimeId;
        vars.insert(vars.end(), {
            L"WSM_INSTANCE_ID=" + guest->id,
            L"WSM_RUNTIME_DIR=" + guest->runtime,
            L"WSM_DATA_DIR=" + guest->data,
            L"WSM_DATA_KEY=" + guest->dataKey,
            L"WSM_REQUIRE_DATA=1",
            L"WSM_DESKTOP_TITLE=" + guest->name,
            L"WSM_GRAPHICS_SERVICES=tiered",
            L"WSM_GRAPHICS_CACHE=" + (cache / L"graphics-v1.pcs").wstring(),
            L"WSM_REIMS_DLL=" + (folder() / L"wsm_reims.dll").wstring()
        });
    }
    std::sort(vars.begin(), vars.end(), [](auto const& a, auto const& b) {
        return CompareStringOrdinal(a.c_str(), -1, b.c_str(), -1, TRUE) == CSTR_LESS_THAN;
    });
    std::vector<wchar_t> block;
    for (auto const& v : vars) block.insert(block.end(), v.c_str(), v.c_str() + v.size() + 1);
    block.push_back(0);
    return block;
}

Handle spawn(wchar_t const* file, Guest const* guest = nullptr, STARTUPINFOEXW* pipes = nullptr,
             std::wstring const& args = {}) {
    auto exe = folder() / file;
    auto cmd = L"\"" + exe.wstring() + L"\"" + args;
    auto data = guest ? pinData(*guest) : Handle{};
    auto env = environment(guest);
    STARTUPINFOW info{};
    info.cb = sizeof(info);
    PROCESS_INFORMATION proc{};
    DWORD flags = CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
    if (pipes) flags |= EXTENDED_STARTUPINFO_PRESENT;
    if (!CreateProcessW(exe.c_str(), cmd.data(), nullptr, nullptr, pipes != nullptr, flags,
                        env.data(), folder().c_str(), pipes ? &pipes->StartupInfo : &info, &proc))
        fail(pipes ? "store_unavailable" : "launch_failed");
    CloseHandle(proc.hThread);
    return Handle(proc.hProcess);
}

struct Pipe {
    Handle read, write;
    Pipe() {
        HANDLE r{}, w{};
        SECURITY_ATTRIBUTES sa{sizeof(sa), nullptr, TRUE};
        if (!CreatePipe(&r, &w, &sa, 0)) fail("store_unavailable");
        read.reset(r);
        write.reset(w);
    }
};

Handle startStore(Pipe& input, Pipe& output) {
    SECURITY_ATTRIBUTES sa{sizeof(sa), nullptr, TRUE};
    Handle err(CreateFileW(L"NUL", GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, &sa,
                           OPEN_EXISTING, 0, nullptr));
    if (err.get() == INVALID_HANDLE_VALUE) {
        err.release();
        fail("store_unavailable");
    }
    // Parallel requests must not inherit one another's pipe ends, otherwise
    // the store may wait for EOF until unrelated work finishes.
    STARTUPINFOEXW info{};
    info.StartupInfo.cb = sizeof(info);
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    info.StartupInfo.hStdInput = input.read.get();
    info.StartupInfo.hStdOutput = output.write.get();
    info.StartupInfo.hStdError = err.get();
    HANDLE inherit[] = {input.read.get(), output.write.get(), err.get()};
    SIZE_T bytes{};
    InitializeProcThreadAttributeList(nullptr, 1, 0, &bytes);
    std::vector<uint8_t> storage(bytes);
    info.lpAttributeList = reinterpret_cast<LPPROC_THREAD_ATTRIBUTE_LIST>(storage.data());
    if (!InitializeProcThreadAttributeList(info.lpAttributeList, 1, 0, &bytes)) fail("store_unavailable");
    std::unique_ptr<_PROC_THREAD_ATTRIBUTE_LIST, decltype(&DeleteProcThreadAttributeList)>
        cleanup(info.lpAttributeList, DeleteProcThreadAttributeList);
    if (!UpdateProcThreadAttribute(info.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                   inherit, sizeof(inherit), nullptr, nullptr)) fail("store_unavailable");
    auto process = spawn(L"wsm-launcher-store.exe", nullptr, &info);
    input.read.reset();
    output.write.reset();
    return process;
}

// Kernel objects are scoped to this logon session and current user. Explicit
// owner checks also reject an object pre-created under the same name.
struct Security {
    std::vector<uint8_t> token;
    PSID user{};
    std::wstring prefix;
    Local descriptor{nullptr, LocalFree};
    SECURITY_ATTRIBUTES attributes{sizeof(SECURITY_ATTRIBUTES), nullptr, FALSE};

    Security() {
        DWORD n{};
        GetTokenInformation(GetCurrentProcessToken(), TokenUser, nullptr, 0, &n);
        token.resize(n);
        if (!GetTokenInformation(GetCurrentProcessToken(), TokenUser, token.data(), n, &n)) fail();
        user = reinterpret_cast<TOKEN_USER*>(token.data())->User.Sid;
        wchar_t* sid{};
        if (!ConvertSidToStringSidW(user, &sid)) fail();
        Local stringSid(sid, LocalFree);
        prefix = std::wstring(L"Local\\WSM.") + sid + L".";
        auto acl = std::wstring(L"O:") + sid + L"D:P(A;;GA;;;" + sid + L")";
        if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(
                acl.c_str(), SDDL_REVISION_1, &attributes.lpSecurityDescriptor, nullptr)) fail();
        descriptor.reset(attributes.lpSecurityDescriptor);
    }

    void verify(HANDLE h) const {
        PSID owner{};
        PSECURITY_DESCRIPTOR desc{};
        if (!h || GetSecurityInfo(h, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION,
                                  &owner, nullptr, nullptr, nullptr, &desc) != ERROR_SUCCESS) fail();
        Local freeDesc(desc, LocalFree);
        if (!owner || !EqualSid(owner, user)) fail();
    }
};

Security& security() {
    static Security s;
    return s;
}

struct Guard {
    HANDLE mutex{};
    explicit Guard(HANDLE h, DWORD timeout = 0) {
        DWORD result = WaitForSingleObject(h, timeout);
        if (result == WAIT_OBJECT_0 || result == WAIT_ABANDONED) mutex = h;
    }
    explicit operator bool() const { return mutex != nullptr; }
    Guard(Guard const&) = delete;
    ~Guard() { if (mutex) ReleaseMutex(mutex); }
};

struct Unmap {
    void operator()(void* view) const noexcept { UnmapViewOfFile(view); }
};

template<class T>
struct Mapping {
    Handle handle;
    std::unique_ptr<T, Unmap> view;

    bool open(std::wstring const& key, bool create, bool readOnly = false) {
        auto& sec = security();
        auto name = sec.prefix + key;
        DWORD access = readOnly ? FILE_MAP_READ : FILE_MAP_WRITE;
        handle.reset(create
            ? CreateFileMappingW(INVALID_HANDLE_VALUE, &sec.attributes, PAGE_READWRITE, 0, sizeof(T), name.c_str())
            : OpenFileMappingW(access | READ_CONTROL, FALSE, name.c_str()));
        if (!handle && !create && GetLastError() == ERROR_FILE_NOT_FOUND) return false;
        sec.verify(handle.get());
        view.reset(static_cast<T*>(MapViewOfFile(handle.get(), access, 0, 0, sizeof(T))));
        if (!view) fail();
        return true;
    }
};

template<class T>
struct Channel : Mapping<T> {
    Handle mutex;
    bool connect(std::wstring const& key, bool create) {
        if (!this->open(key, create)) return false;
        auto& sec = security();
        mutex.reset(CreateMutexW(&sec.attributes, FALSE, (sec.prefix + key + L".lock").c_str()));
        sec.verify(mutex.get());
        return true;
    }
    T& data() { return *this->view; }
};

// PID reuse is possible. The process birth time identifies this boot, and
// every newly opened peer must also have the expected absolute image path.
struct Owner {
    DWORD pid;
    FILETIME created;
    bool operator==(Owner const& other) const {
        return pid == other.pid && CompareFileTime(&created, &other.created) == 0;
    }
};

Owner identity(HANDLE process) {
    Owner owner{GetProcessId(process)};
    FILETIME exit{}, kernel{}, user{};
    if (!owner.pid || !GetProcessTimes(process, &owner.created, &exit, &kernel, &user)) fail();
    return owner;
}

Handle peer(Owner owner, wchar_t const* image) {
    if (!owner.pid) return {};
    Handle process(OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, FALSE, owner.pid));
    if (!process) {
        if (GetLastError() != ERROR_INVALID_PARAMETER) fail("session_busy");
        return {};
    }
    if (WaitForSingleObject(process.get(), 0) != WAIT_TIMEOUT || identity(process.get()) != owner)
        return {};
    DWORD len = 32768;
    std::wstring path(len, L'\0');
    if (!QueryFullProcessImageNameW(process.get(), 0, path.data(), &len) ||
        CompareStringOrdinal(path.c_str(), -1, (folder() / image).c_str(), -1, TRUE) != CSTR_EQUAL)
        fail("session_busy");
    return process;
}

constexpr DWORD protocol = 3;
constexpr wchar_t guestFile[] = L"Wsm.Guest.exe";
constexpr wchar_t launcherFile[] = L"Wsm.Launcher.exe";
// Scope launcher commands to this installation. A side-by-side build or the
// isolated test executable must not consume commands meant for another one.
std::wstring inboxKey() {
    auto name = folder().wstring();
    CharUpperBuffW(name.data(), static_cast<DWORD>(name.size()));
    return L"Launcher." + std::to_wstring(protocol) + L"." + std::to_wstring(std::hash<std::wstring>{}(name));
}
constexpr ULONGLONG leaseMs = 2000;

struct Control {
    DWORD version;
    Owner owner;
    wchar_t id[33];
    HWND window;
    uint64_t activate, refresh;
    wchar_t title[129];
    uint64_t subscription, expires;
    SessionProgress progress;
};

struct Frame {
    DWORD version;
    Owner owner;
    wchar_t id[33];
    uint64_t subscription, sequence;
    DWORD width, height, stride;
    uint8_t pixels[previewBytes];
};

std::wstring frameKey(std::wstring const& id, Owner owner) {
    return id + L".frame." + std::to_wstring(owner.pid) + L"." +
           std::to_wstring(owner.created.dwHighDateTime) + L"." +
           std::to_wstring(owner.created.dwLowDateTime);
}

struct Action {
    wchar_t id[33];
    DWORD edit;
};

struct Inbox {
    DWORD version;
    Owner owner;
    uint64_t read, write;
    Action actions[32];
};

void enqueue(Inbox& inbox, Action action) {
    if (inbox.write - inbox.read >= std::size(inbox.actions)) fail("session_busy");
    inbox.actions[inbox.write++ % std::size(inbox.actions)] = action;
    AllowSetForegroundWindow(inbox.owner.pid);
}
} // namespace

std::string request(std::string const& json, std::function<void(std::string const&)> progress) {
    Pipe input, output;
    auto process = startStore(input, output);
    DWORD sent{};
    if (json.size() > MAXDWORD ||
        !WriteFile(input.write.get(), json.data(), static_cast<DWORD>(json.size()), &sent, nullptr) ||
        sent != json.size()) fail("store_unavailable");
    input.write.reset();

    std::string pending, result;
    auto line = [&](std::string s) {
        if (!s.empty() && s.back() == '\r') s.pop_back();
        if (s.empty()) return;
        if (s.find("\"stage\":") != s.npos) {
            if (progress) progress(s);
        } else {
            result = std::move(s);
        }
    };
    for (;;) {
        char buffer[8192];
        DWORD bytes{};
        if (!ReadFile(output.read.get(), buffer, sizeof(buffer), &bytes, nullptr)) {
            if (GetLastError() != ERROR_BROKEN_PIPE) fail("store_unavailable");
            break;
        }
        if (!bytes) break;
        pending.append(buffer, bytes);
        size_t begin = 0;
        for (auto end = pending.find('\n'); end != pending.npos; end = pending.find('\n', begin)) {
            line(pending.substr(begin, end - begin));
            begin = end + 1;
        }
        pending.erase(0, begin);
    }
    line(std::move(pending));
    DWORD code{};
    if (WaitForSingleObject(process.get(), INFINITE) != WAIT_OBJECT_0 ||
        !GetExitCodeProcess(process.get(), &code) || code || result.empty()) fail("store_unavailable");
    return result;
}

struct Session::State {
    std::wstring id;
    Channel<Control> channel;
    Handle process;
    Owner owner{};
    Mapping<Frame> frame;
    std::wstring key;
    uint64_t subscription{}, sequence{};
    bool subscribed{}, pendingActivation{};
    wchar_t pendingTitle[129]{};

    bool matches() {
        auto& ctl = channel.data();
        return ctl.version == protocol && ctl.owner == owner &&
            wmemcmp(ctl.id, id.c_str(), std::size(ctl.id)) == 0 &&
            WaitForSingleObject(process.get(), 0) == WAIT_TIMEOUT;
    }

    // No UI call waits on a guest. Defer a colliding command to the next poll.
    HWND sync() {
        Guard guard(channel.mutex.get());
        if (!guard || !matches()) return nullptr;
        auto& ctl = channel.data();
        if (pendingTitle[0]) {
            wcscpy_s(ctl.title, pendingTitle);
            ++ctl.refresh;
            pendingTitle[0] = 0;
        }
        if (pendingActivation) {
            ++ctl.activate;
            pendingActivation = false;
        }
        if (!subscribed && subscription) {
            if (ctl.subscription == subscription) ctl.expires = 0;
            subscription = 0;
        }
        DWORD pid{};
        return ctl.window && GetWindowThreadProcessId(ctl.window, &pid) && pid == owner.pid &&
            GetPropW(ctl.window, L"Wsm.Guest") ? ctl.window : nullptr;
    }

    ~State() {
        subscribed = false;
        if (process) sync();
    }

    bool connect(Guest const& guest, bool start) {
        if (!validId(guest.id)) fail();
        id = guest.id;
        if (!channel.connect(id, start)) return false;
        Guard guard(channel.mutex.get(), start ? 2000 : 0);
        if (!guard) fail("session_busy");
        auto& ctl = channel.data();
        if (ctl.version) {
            if (ctl.version != protocol || wmemcmp(ctl.id, id.c_str(), std::size(ctl.id)))
                fail("session_busy");
            process = peer(ctl.owner, guestFile);
        }
        if (!process) {
            if (!start) return false;
            if (!validId(guest.runtimeId, 64) || !fs::path(guest.data).is_absolute() ||
                !fs::path(guest.runtime).is_absolute()) fail();
            requireComponents(folder());
            process = spawn(guestFile, &guest);
            ctl = {};
            ctl.owner = identity(process.get());
            wcscpy_s(ctl.id, id.c_str());
            ctl.version = protocol;
        } else if (start) {
            AllowSetForegroundWindow(ctl.owner.pid);
            ++ctl.activate;
        }
        owner = ctl.owner;
        key = frameKey(id, owner);
        return true;
    }
};

Session::Session() noexcept = default;
Session::~Session() = default;
Session::Session(Session&&) noexcept = default;
Session& Session::operator=(Session&&) noexcept = default;

void Session::start(Guest const& guest) {
    auto next = std::make_unique<State>();
    try {
        next->connect(guest, true);
    } catch (fs::filesystem_error const&) {
        fail();
    }
    state = std::move(next);
}

bool Session::reconnect(Guest const& guest) noexcept {
    try {
        auto next = std::make_unique<State>();
        if (!next->connect(guest, false)) return false;
        state = std::move(next);
        return true;
    } catch (...) {
        return false;
    }
}

std::optional<DWORD> Session::exitCode() const noexcept {
    if (!state || WaitForSingleObject(state->process.get(), 0) == WAIT_TIMEOUT) return {};
    DWORD code{};
    return GetExitCodeProcess(state->process.get(), &code) ? code : 1;
}

bool Session::hasWindow() const noexcept {
    return state && state->sync();
}

std::optional<SessionProgress> Session::progress() const noexcept {
    if (!state) return {};
    Guard guard(state->channel.mutex.get());
    if (!guard || !state->matches()) return {};
    return state->channel.data().progress;
}

bool Session::activate() const noexcept {
    if (!state || exitCode()) return false;
    AllowSetForegroundWindow(state->owner.pid);
    state->pendingActivation = true;
    state->sync();
    return true;
}

void Session::rename(std::wstring const& name) const noexcept {
    if (!state || name.empty() || name.size() >= std::size(state->pendingTitle)) return;
    wcscpy_s(state->pendingTitle, name.c_str());
    state->sync();
}

void Session::subscribe(bool enabled) noexcept {
    if (!state || state->subscribed == enabled) return;
    state->subscribed = enabled;
    if (!enabled) {
        state->frame = {};
        state->sync();
    } else {
        state->subscription = 0;
    }
}

bool Session::preview(std::span<uint8_t> bgra) noexcept {
    if (!state || !state->subscribed || bgra.size() != previewBytes) return false;
    auto& s = *state;
    Guard guard(s.channel.mutex.get());
    if (!guard || !s.matches()) return false;
    auto& ctl = s.channel.data();
    auto now = GetTickCount64();
    if (!s.subscription || ctl.expires <= now || ctl.subscription != s.subscription) {
        s.subscription = ++ctl.subscription;
        s.sequence = 0;
    }
    ctl.expires = now + leaseMs;
    if (!s.frame.view) {
        try {
            if (!s.frame.open(s.key, false, true)) return false;
        } catch (...) {
            return false;
        }
    }
    auto const& frame = *s.frame.view;
    if (frame.version != protocol || frame.owner != s.owner ||
        wmemcmp(frame.id, s.id.c_str(), std::size(frame.id)) ||
        frame.subscription != s.subscription || frame.sequence <= s.sequence ||
        frame.width != previewWidth || frame.height != previewHeight || frame.stride != previewWidth * 4)
        return false;
    memcpy(bgra.data(), frame.pixels, previewBytes);
    s.sequence = frame.sequence;
    return true;
}

struct GuestChannel::State {
    Channel<Control> channel;
    Mapping<Frame> frame;
    Owner owner = identity(GetCurrentProcess());
    uint64_t activation{}, refresh{}, subscription{}, published{}, nextFrame{};
    SessionProgress progress;
};

GuestChannel::GuestChannel() : state(std::make_unique<State>()) {
    auto id = instanceId();
    auto& s = *state;
    s.channel.connect(id, true);
    Guard guard(s.channel.mutex.get(), 2000);
    if (!guard) fail("session_busy");
    auto& ctl = s.channel.data();
    // If the launcher closed before this process loaded XAML the original
    // anonymous mapping may already be gone. Re-publish our own identity.
    if (!ctl.version) {
        ctl.owner = s.owner;
        wcscpy_s(ctl.id, id.c_str());
        ctl.version = protocol;
    }
    if (ctl.version != protocol || ctl.owner != s.owner ||
        wmemcmp(ctl.id, id.c_str(), std::size(ctl.id))) fail("session_busy");
    s.frame.open(frameKey(id, s.owner), true);
    auto& frame = *s.frame.view;
    frame.version = protocol;
    frame.owner = s.owner;
    wcscpy_s(frame.id, id.c_str());
    frame.width = previewWidth;
    frame.height = previewHeight;
    frame.stride = previewWidth * 4;
}

GuestChannel::~GuestChannel() = default;

void GuestChannel::attach(HWND hwnd) {
    Guard guard(state->channel.mutex.get(), 100);
    if (!guard || !SetPropW(hwnd, L"Wsm.Guest", reinterpret_cast<HANDLE>(1))) fail();
    state->channel.data().window = hwnd;
}

void GuestChannel::progress(SessionProgress value) noexcept {
    state->progress = value;
}

GuestCommand GuestChannel::poll() {
    GuestCommand cmd;
    auto& s = *state;
    Guard guard(s.channel.mutex.get());
    if (!guard) return cmd;
    auto& ctl = s.channel.data();
    if (ctl.owner != s.owner || ctl.version != protocol) return cmd;
    ctl.progress = s.progress;
    if (s.activation != ctl.activate) {
        cmd.activate = true;
        s.activation = ctl.activate;
    }
    if (s.refresh != ctl.refresh) {
        ctl.title[std::size(ctl.title) - 1] = 0;
        cmd.name = ctl.title;
        cmd.refresh = true;
        s.refresh = ctl.refresh;
    }
    auto now = GetTickCount64();
    bool subscribed = ctl.expires > now && s.published == ctl.subscription;
    if (s.published && (!subscribed || !s.progress.presented)) {
        auto& frame = *s.frame.view;
        SecureZeroMemory(frame.pixels, sizeof(frame.pixels));
        // A reset keeps the same window and subscription. Clear the launcher's
        // cached image and request a fresh frame even if its serial repeats.
        if (subscribed) ++frame.sequence;
        else frame.subscription = 0;
        s.published = 0;
    }
    if (ctl.expires > now && (s.subscription != ctl.subscription || now >= s.nextFrame)) {
        s.subscription = ctl.subscription;
        s.nextFrame = now + 334;
        cmd.preview = true;
        cmd.forceFrame = s.published != s.subscription;
    }
    return cmd;
}

bool GuestChannel::publish(std::span<uint8_t const> bgra) noexcept {
    if (bgra.size() != previewBytes) return false;
    auto& s = *state;
    Guard guard(s.channel.mutex.get());
    if (!guard) return false;
    auto const& ctl = s.channel.data();
    if (ctl.owner != s.owner || ctl.subscription != s.subscription || ctl.expires <= GetTickCount64()) return false;
    auto& frame = *s.frame.view;
    frame.subscription = s.subscription;
    memcpy(frame.pixels, bgra.data(), previewBytes);
    ++frame.sequence;
    s.published = s.subscription;
    return true;
}

struct LauncherChannel::State {
    Channel<Inbox> channel;
    bool primary{};
};

LauncherChannel::LauncherChannel() : state(std::make_unique<State>()) {
    int argc{};
    auto argv = CommandLineToArgvW(GetCommandLineW(), &argc);
    Local freeArgs(argv, LocalFree);
    Action action{};
    if (argv && argc == 3 && validId(argv[2]) &&
        (!wcscmp(argv[1], L"--edit") || !wcscmp(argv[1], L"--show"))) {
        action.edit = !wcscmp(argv[1], L"--edit");
        wcscpy_s(action.id, argv[2]);
    }
    state->channel.connect(inboxKey(), true);
    Guard guard(state->channel.mutex.get(), 2000);
    if (!guard) fail("session_busy");
    auto& inbox = state->channel.data();
    if (inbox.version && inbox.version != protocol) fail("session_busy");
    if (!peer(inbox.owner, launcherFile)) {
        inbox = {};
        inbox.version = protocol;
        inbox.owner = identity(GetCurrentProcess());
        state->primary = true;
    }
    enqueue(inbox, action);
}

LauncherChannel::~LauncherChannel() = default;
bool LauncherChannel::primary() const noexcept { return state->primary; }

LauncherCommand LauncherChannel::poll() {
    if (!primary()) return {};
    Guard guard(state->channel.mutex.get());
    if (!guard) return {};
    auto& inbox = state->channel.data();
    if (inbox.read == inbox.write) return {};
    auto action = inbox.actions[inbox.read++ % std::size(inbox.actions)];
    action.id[std::size(action.id) - 1] = 0;
    if (action.id[0] && !validId(action.id)) return {};
    return {action.id, action.edit != 0, true};
}

bool openLauncher(bool edit) noexcept {
    try {
        auto id = instanceId();
        Channel<Inbox> channel;
        if (channel.connect(inboxKey(), false)) {
            Guard guard(channel.mutex.get());
            if (guard) {
                auto& inbox = channel.data();
                if (inbox.version == protocol && peer(inbox.owner, launcherFile)) {
                    Action action{};
                    wcscpy_s(action.id, id.c_str());
                    action.edit = edit;
                    enqueue(inbox, action);
                    return true;
                }
            }
        }
        spawn(launcherFile, nullptr, nullptr, (edit ? L" --edit " : L" --show ") + id);
        return true;
    } catch (...) {
        return false;
    }
}

} // namespace wsm
