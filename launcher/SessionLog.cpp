#include "SessionLog.h"
#include <format>
#include <fstream>

namespace ui {
namespace fs = std::filesystem;

bool saveFile(fs::path const& path, std::string const& bytes) {
    auto temp = path.wstring() + L"." + std::to_wstring(GetCurrentProcessId()) + L".tmp";
    HANDLE file = CreateFileW(temp.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_NEW, 0, nullptr);
    if (file == INVALID_HANDLE_VALUE) return false;
    DWORD written{};
    bool ok = WriteFile(file, bytes.data(), static_cast<DWORD>(bytes.size()), &written, nullptr)
        && written == bytes.size() && FlushFileBuffers(file);
    CloseHandle(file);
    if (ok && MoveFileExW(temp.c_str(), path.c_str(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH))
        return true;
    DeleteFileW(temp.c_str());
    return false;
}

namespace {
bool directory(fs::path const& dir) {
    auto attr = GetFileAttributesW(dir.c_str());
    return attr != INVALID_FILE_ATTRIBUTES && (attr & FILE_ATTRIBUTE_DIRECTORY)
        && !(attr & FILE_ATTRIBUTE_REPARSE_POINT);
}
}

SessionLog SessionLog::read(fs::path const& instance) noexcept try {
    auto dir = instance / L"Logs";
    if (!directory(instance) || !directory(dir)) return {};
    auto path = dir / L"latest.json";
    auto attrs = GetFileAttributesW(path.c_str());
    if (attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_REPARSE_POINT)) return {};
    auto n = fs::file_size(path);
    if (!n || n > 4096) return {};
    std::string bytes(size_t(n), '\0');
    if (!std::ifstream(path, std::ios::binary).read(bytes.data(), n)) return {};
    auto data = JsonObject::Parse(to_hstring(bytes));
    auto number = [&](hstring const& key) {
        double v = data.GetNamedNumber(key);
        if (v < 0 || v > 9007199254740991.0) throw hresult_invalid_argument();
        return uint64_t(v);
    };
    if (number(L"schema") != 1) return {};
    auto code = data.GetNamedNumber(L"exit");
    if (code < -1 || code > 5) return {};
    return {number(L"boot"), number(L"elapsedMs"), number(L"firstFrameMs"),
        uint32_t(number(L"width")), uint32_t(number(L"height")), uint32_t(number(L"scale")),
        uint32_t(number(L"setup")) & 3u, int(code)};
} catch (...) { return {}; }

bool SessionLog::dismissed(fs::path const& instance) const noexcept try {
    if (!boot) return false;
    auto path = instance / L"Logs" / L"dismissed";
    auto attrs = GetFileAttributesW(path.c_str());
    if (attrs == INVALID_FILE_ATTRIBUTES || (attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)))
        return false;
    uint64_t value{};
    return (std::ifstream(path) >> value) && value == boot;
} catch (...) { return false; }

bool SessionLog::dismiss(fs::path const& instance) const noexcept try {
    auto dir = instance / L"Logs";
    return boot && directory(instance) && directory(dir) && saveFile(dir / L"dismissed", std::to_string(boot));
} catch (...) { return false; }

bool SessionLog::write(fs::path const& instance, bool rotate) const noexcept try {
    if (!directory(instance)) return false;
    auto dir = instance / L"Logs";
    CreateDirectoryW(dir.c_str(), nullptr);
    if (!directory(dir)) return false;
    auto path = dir / L"latest.json";
    auto bytes = std::format(
        R"({{"schema":1,"boot":{},"elapsedMs":{},"firstFrameMs":{},"width":{},"height":{},"scale":{},"setup":{},"exit":{}}})",
        boot, elapsed, firstFrame, width, height, scale, setup, exitCode);
    if (rotate && GetFileAttributesW(path.c_str()) != INVALID_FILE_ATTRIBUTES) {
        auto attrs = GetFileAttributesW(path.c_str());
        if (!(attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)))
            MoveFileExW(path.c_str(), (dir / L"previous.json").c_str(), MOVEFILE_REPLACE_EXISTING);
    }
    return saveFile(path, bytes);
} catch (...) { return false; }

hstring SessionLog::describe() const {
    if (!boot) return tr(L"NoSessionLog");
    auto phase = (setup & 2) ? tr(L"SetupRecorded") : (setup & 1) ? tr(L"SetupObserved") : tr(L"SetupUnknown");
    auto frame = firstFrame ? format(L"FirstFrame", {to_hstring(firstFrame), to_hstring(width),
        to_hstring(height), to_hstring(scale)}) : tr(L"NoFrame");
    auto reason = exitCode < 0 ? tr(L"ExitUnknown") : format(L"ExitCode", {to_hstring(exitCode)});
    return format(L"LastSession", {to_hstring(elapsed / 1000), frame, phase, reason});
}
}
