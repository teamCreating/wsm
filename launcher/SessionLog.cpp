#include "SessionLog.h"
#include <windows.h>
#include <format>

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

bool SessionLog::write(fs::path const& instance, bool rotate) const noexcept try {
    if (!directory(instance)) return false;
    auto dir = instance / L"Logs";
    CreateDirectoryW(dir.c_str(), nullptr);
    if (!directory(dir)) return false;
    auto path = dir / L"latest.json";
    auto bytes = std::format(
        R"({{"schema":1,"boot":{},"elapsedMs":{},"firstFrameMs":{},"width":{},"height":{},"scale":{}}})",
        boot, elapsed, firstFrame, width, height, scale);
    if (rotate) {
        auto attrs = GetFileAttributesW(path.c_str());
        if (attrs != INVALID_FILE_ATTRIBUTES && !(attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)))
            MoveFileExW(path.c_str(), (dir / L"previous.json").c_str(), MOVEFILE_REPLACE_EXISTING);
    }
    return saveFile(path, bytes);
} catch (...) { return false; }

} // namespace ui
