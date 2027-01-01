#include "Download.h"

#include <windows.h>
#include <bcrypt.h>
#include <winhttp.h>
#include <algorithm>
#include <array>
#include <filesystem>
#include <future>
#include <memory>
#include <span>
#include <stdexcept>
#include <vector>

#pragma comment(lib, "winhttp.lib")
#pragma comment(lib, "bcrypt.lib")

namespace wsm {
namespace {
namespace fs = std::filesystem;
using Bytes = std::vector<uint8_t>;
using Progress = std::function<void(uint64_t, uint64_t)>;
constexpr size_t chunk = 8 * 1024 * 1024;
constexpr wchar_t server[] = L"updates.cdn-apple.com";
constexpr std::wstring_view origin = L"https://updates.cdn-apple.com";

[[noreturn]] void error(char const* code) { throw std::runtime_error(code); }
void checkPause(std::atomic_bool const& pause) {
    if (pause) error("download_paused");
}

// Only this pinned HTTPS origin is allowed, including every redirect. The
// authority is never parsed from the URL and passed to WinHttpConnect.
std::wstring pathFor(std::wstring_view url) {
    if (url.starts_with(origin)) url.remove_prefix(origin.size());
    if (!url.starts_with(L"/") || url.starts_with(L"//") || url.size() > 8192 ||
        std::any_of(url.begin(), url.end(), [](wchar_t c) {
            return c <= 0x20 || c >= 0x7f || c == L'\\' || c == L'#';
        })) error("download_source");
    return std::wstring(url);
}

bool strong(std::wstring_view tag) {
    if (tag.size() < 2 || tag.front() != L'"' || tag.back() != L'"') return false;
    return std::all_of(tag.begin() + 1, tag.end() - 1, [](wchar_t c) {
        return c >= 0x21 && c <= 0x7e && c != L'"';
    });
}

struct Changed {};
struct Headers {
    DWORD status{};
    std::wstring length, range, etag;

    void requireRange(uint64_t start, uint64_t end, uint64_t total, std::wstring const& expected) const {
        if (status != 206 || length != std::to_wstring(end - start + 1) ||
            range != L"bytes " + std::to_wstring(start) + L"-" + std::to_wstring(end) +
                     L"/" + std::to_wstring(total) || (!expected.empty() && expected != etag))
            throw Changed{};
    }
};

struct CloseHttp {
    void operator()(HINTERNET h) const { WinHttpCloseHandle(h); }
};
using Http = std::unique_ptr<void, CloseHttp>;

struct Response {
    Http request;
    Headers headers;

    std::wstring header(DWORD query) {
        wchar_t value[8193]{};
        DWORD size = sizeof(value), index = 0;
        if (!WinHttpQueryHeaders(request.get(), query, nullptr, value, &size, &index)) {
            if (GetLastError() == ERROR_WINHTTP_HEADER_NOT_FOUND) return {};
            error("download_source");
        }
        std::wstring result(value, size / sizeof(wchar_t));
        size = sizeof(value);
        if (WinHttpQueryHeaders(request.get(), query, nullptr, value, &size, &index) ||
            GetLastError() != ERROR_WINHTTP_HEADER_NOT_FOUND) error("download_source");
        return result;
    }

    DWORD read(uint8_t* bytes, DWORD size) {
        DWORD n{};
        if (!WinHttpReadData(request.get(), bytes, size, &n)) error("download_network");
        return n;
    }
};

struct Network {
    std::wstring path;
    Http session, connection;

    Response get(uint64_t start, uint64_t end, std::wstring const& validator, bool ranged) const {
        auto target = path;
        std::wstring requestHeaders = L"Accept-Encoding: identity\r\n";
        if (ranged) {
            requestHeaders += L"Range: bytes=" + std::to_wstring(start) + L"-" + std::to_wstring(end) + L"\r\n";
            if (!validator.empty()) requestHeaders += L"If-Range: " + validator + L"\r\n";
        }
        for (unsigned redirects = 0; redirects <= 5; ++redirects) {
            Response reply{Http(WinHttpOpenRequest(connection.get(), L"GET", target.c_str(),
                nullptr, nullptr, WINHTTP_DEFAULT_ACCEPT_TYPES, WINHTTP_FLAG_SECURE)), {}};
            auto h = reply.request.get();
            DWORD disable = WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
            if (!h || !WinHttpSetOption(h, WINHTTP_OPTION_DISABLE_FEATURE, &disable, sizeof(disable)) ||
                !WinHttpSendRequest(h, requestHeaders.c_str(), static_cast<DWORD>(requestHeaders.size()),
                                    nullptr, 0, 0, 0) || !WinHttpReceiveResponse(h, nullptr))
                error("download_network");
            auto& status = reply.headers.status;
            DWORD bytes = sizeof(status);
            if (!WinHttpQueryHeaders(h, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                                     nullptr, &status, &bytes, nullptr)) error("download_network");
            if (status == 301 || status == 302 || status == 303 || status == 307 || status == 308) {
                target = pathFor(reply.header(WINHTTP_QUERY_LOCATION));
                continue;
            }
            if (status == 416 || status == 412) throw Changed{};
            if (status != 206 && status != 200) error("download_network");
            auto encoding = reply.header(WINHTTP_QUERY_CONTENT_ENCODING);
            if (!encoding.empty() && encoding != L"identity") error("download_source");
            reply.headers.length = reply.header(WINHTTP_QUERY_CONTENT_LENGTH);
            reply.headers.range = reply.header(WINHTTP_QUERY_CONTENT_RANGE);
            reply.headers.etag = reply.header(WINHTTP_QUERY_ETAG);
            return reply;
        }
        error("download_source");
    }

    explicit Network(std::wstring const& url, DWORD threads) : path(pathFor(url)) {
        session.reset(WinHttpOpen(L"WSM/1.0", WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                                  nullptr, nullptr, 0));
        if (!session || !WinHttpSetTimeouts(session.get(), 10000, 10000, 15000, 15000)) error("download_network");
        if (!WinHttpSetOption(session.get(), WINHTTP_OPTION_MAX_CONNS_PER_SERVER, &threads, sizeof(threads)))
            error("download_network");
        connection.reset(WinHttpConnect(session.get(), server, INTERNET_DEFAULT_HTTPS_PORT, 0));
        if (!connection) error("download_network");
    }
};

void disk(BOOL success) {
    if (success) return;
    auto e = GetLastError();
    if (e == ERROR_DISK_FULL || e == ERROR_HANDLE_DISK_FULL) error("no_space");
    if (e == ERROR_SHARING_VIOLATION) error("download_busy");
    error("download_io");
}

struct CloseFile {
    void operator()(HANDLE h) const { CloseHandle(h); }
};
using File = std::unique_ptr<void, CloseFile>;

File openFile(fs::path const& path, bool writable) {
    auto raw = CreateFileW(path.c_str(), writable ? GENERIC_READ | GENERIC_WRITE : GENERIC_READ,
                           writable ? 0 : FILE_SHARE_READ, nullptr, writable ? OPEN_ALWAYS : OPEN_EXISTING,
                           FILE_FLAG_OPEN_REPARSE_POINT, nullptr);
    disk(raw != INVALID_HANDLE_VALUE);
    File file(raw);
    BY_HANDLE_FILE_INFORMATION info{};
    disk(GetFileInformationByHandle(raw, &info));
    if ((info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) ||
        info.nNumberOfLinks != 1) error("download_io");
    return file;
}

uint64_t sizeOf(File const& file) {
    LARGE_INTEGER size{};
    disk(GetFileSizeEx(file.get(), &size));
    return static_cast<uint64_t>(size.QuadPart);
}

void seek(File const& file, uint64_t pos) {
    LARGE_INTEGER offset{};
    offset.QuadPart = static_cast<LONGLONG>(pos);
    disk(SetFilePointerEx(file.get(), offset, nullptr, FILE_BEGIN));
}

void write(File const& file, void const* bytes, DWORD n) {
    DWORD written{};
    disk(WriteFile(file.get(), bytes, n, &written, nullptr));
    if (written != n) error("download_io");
}

bool verify(File const& file, uint64_t total, std::wstring const& expected, std::atomic_bool const& pause) {
    if (sizeOf(file) != total) return false;
    seek(file, 0);
    BCRYPT_HASH_HANDLE handle{};
    if (BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &handle, nullptr, 0, nullptr, 0, 0) < 0)
        error("download_io");
    std::unique_ptr<void, decltype(&BCryptDestroyHash)> hash(handle, BCryptDestroyHash);
    Bytes bytes(1024 * 1024);
    for (uint64_t offset = 0; offset < total;) {
        checkPause(pause);
        DWORD n{};
        disk(ReadFile(file.get(), bytes.data(), static_cast<DWORD>(bytes.size()), &n, nullptr));
        if (!n || BCryptHashData(hash.get(), bytes.data(), n, 0) < 0) error("download_io");
        offset += n;
    }
    uint8_t sha[32]{};
    if (BCryptFinishHash(hash.get(), sha, sizeof(sha), 0) < 0) error("download_io");
    constexpr auto hex = L"0123456789abcdef";
    std::wstring digest;
    for (auto b : sha) {
        digest += hex[b >> 4];
        digest += hex[b & 15];
    }
    return digest == expected;
}

void space(fs::path const& folder, uint64_t remaining, uint64_t reserve) {
    ULARGE_INTEGER available{};
    disk(GetDiskFreeSpaceExW(folder.c_str(), &available, nullptr, nullptr));
    if (available.QuadPart < reserve || available.QuadPart - reserve < remaining) error("no_space");
}

// Fetch ranges concurrently, but only commit a contiguous prefix in order.
// An interrupted write may leave extra bytes. Length alone never earns credit.
struct Transfer {
    std::wstring url, sha;
    uint64_t total;
    fs::path folder;
    std::atomic_bool const& pause;
    Progress progress;
    uint64_t reserve = prepareSpace;
    unsigned parallel = defaultDownloadThreads;
    File part{};
    uint64_t done{};
    std::wstring tag{};

    std::wstring prefix() const {
        return L"WSM1\n" + url + L"\n" + sha + L"\n" + std::to_wstring(total) + L"\n";
    }

    void resume() {
        auto path = folder / L"resume";
        if (!fs::exists(path)) return;
        auto file = openFile(path, false);
        auto bytes = sizeOf(file);
        if (bytes > 65536 || bytes % sizeof(wchar_t)) return;
        std::wstring state(bytes / sizeof(wchar_t), 0);
        DWORD count{};
        disk(ReadFile(file.get(), state.data(), static_cast<DWORD>(bytes), &count, nullptr));
        auto key = prefix();
        if (count != bytes || !state.starts_with(key)) return;
        auto split = state.find(L'\n', key.size());
        if (split == state.npos || split + 1 == state.size()) return;
        auto saved = state.substr(key.size(), split - key.size());
        if (!saved.empty() && !strong(saved)) return;
        uint64_t offset = 0;
        for (auto c : std::wstring_view(state).substr(split + 1)) {
            if (c < L'0' || c > L'9' || offset > total / 10) return;
            offset = offset * 10 + c - L'0';
        }
        if (offset > total || offset > sizeOf(part)) return;
        tag = saved;
        done = offset;
    }

    void commit() {
        disk(FlushFileBuffers(part.get()));
        auto tmp = folder / L"resume.tmp";
        auto state = prefix() + tag + L"\n" + std::to_wstring(done);
        {
            auto file = openFile(tmp, true);
            write(file, state.data(), static_cast<DWORD>(state.size() * sizeof(wchar_t)));
            disk(SetEndOfFile(file.get()));
            disk(FlushFileBuffers(file.get()));
        }
        disk(MoveFileExW(tmp.c_str(), (folder / L"resume").c_str(),
                         MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH));
        if (progress) progress(done, total);
    }

    void begin(std::wstring const& etag, bool reset) {
        std::wstring trusted = strong(etag) ? etag : L"";
        if (reset || tag != trusted) done = 0;
        tag = std::move(trusted);
        seek(part, done);
        disk(SetEndOfFile(part.get()));
        space(folder, total - done, reserve);
        commit();
    }

    Bytes read(auto& response, uint64_t length, bool last) const {
        Bytes bytes(static_cast<size_t>(length));
        size_t pos = 0;
        while (pos < bytes.size()) {
            checkPause(pause);
            auto n = response.read(bytes.data() + pos,
                static_cast<DWORD>(std::min<size_t>(256 * 1024, bytes.size() - pos)));
            if (!n) error("download_network");
            pos += n;
        }
        uint8_t extra{};
        if (last && response.read(&extra, 1)) throw Changed{};
        return bytes;
    }

    void append(Bytes const& bytes) {
        checkPause(pause);
        space(folder, total - done, reserve);
        write(part, bytes.data(), static_cast<DWORD>(bytes.size()));
        done += bytes.size();
        commit();
    }

    void receive(auto const& network, bool ranged) {
        auto probe = network.get(0, 0, {}, ranged);
        auto const& h = probe.headers;
        if (h.status == 200) {
            if (h.length != std::to_wstring(total) || !h.range.empty()) error("download_source");
            begin(h.etag, true);
            while (done < total) {
                auto n = std::min<uint64_t>(chunk, total - done);
                append(read(probe, n, n == total - done));
            }
            return;
        }
        if (!ranged) error("download_source");
        h.requireRange(0, 0, total, {});
        read(probe, 1, true);
        begin(h.etag, false);
        while (done < total) {
            checkPause(pause);
            std::vector<std::future<Bytes>> requests;
            for (auto pos = done; pos < total && requests.size() < parallel; pos += chunk) {
                requests.emplace_back(std::async(std::launch::async, [&, pos] {
                    checkPause(pause);
                    auto end = std::min<uint64_t>(total, pos + chunk) - 1;
                    auto response = network.get(pos, end, tag, true);
                    response.headers.requireRange(pos, end, total, tag);
                    return read(response, end - pos + 1, true);
                }));
            }
            for (auto& request : requests) append(request.get());
        }
    }

    std::wstring run(auto const& network) {
        checkPause(pause);
        if (!parallel || parallel > maxDownloadThreads || !total || total > INT64_MAX || sha.size() != 64 ||
            sha.find_first_not_of(L"0123456789abcdef") != sha.npos || !url.starts_with(origin))
            error("download_source");
        pathFor(url);
        if (!folder.is_absolute() || folder.root_name().wstring().size() != 2 ||
            GetDriveTypeW(folder.root_path().c_str()) == DRIVE_REMOTE) error("download_io");
        fs::create_directories(folder);
        for (auto const& subdir : {fs::path(L"Downloads"), fs::path(sha)}) {
            folder /= subdir;
            fs::create_directory(folder);
            if (GetFileAttributesW(folder.c_str()) & FILE_ATTRIBUTE_REPARSE_POINT) error("download_io");
        }
        auto lock = openFile(folder / L"download.lock", true);
        auto result = folder / L"firmware.ipsw";
        auto temp = folder / L"firmware.part";
        if (fs::exists(result)) {
            if (progress) progress(total, total);
            if (verify(openFile(result, false), total, sha, pause)) return result.wstring();
            quarantine(result);
        }
        part = openFile(temp, true);
        resume();
        seek(part, done);
        disk(SetEndOfFile(part.get()));
        space(folder, total - done, reserve);
        if (done == total && progress) progress(done, total);
        // Re-probe a changed resource once, then allow only a full, validated
        // response. Never append a 200 body to an earlier partial transfer.
        for (int attempt = 0; done < total; ++attempt) {
            checkPause(pause);
            try {
                receive(network, attempt < 2);
            } catch (Changed const&) {
                if (attempt >= 2) error("download_source");
            }
        }
        bool valid = verify(part, total, sha, pause);
        part.reset();
        checkPause(pause);
        if (!valid) quarantine(temp);
        disk(MoveFileExW(temp.c_str(), result.c_str(), MOVEFILE_WRITE_THROUGH));
        DeleteFileW((folder / L"resume").c_str());
        return result.wstring();
    }

    [[noreturn]] void quarantine(fs::path const& path) {
        auto bad = path.wstring() + L".invalid." + std::to_wstring(GetTickCount64());
        disk(MoveFileExW(path.c_str(), bad.c_str(), MOVEFILE_WRITE_THROUGH));
        error("hash_mismatch");
    }
};
} // namespace

std::wstring download(std::wstring const& url, std::wstring const& sha256, uint64_t total,
                      std::wstring const& storage, std::atomic_bool const& pause, Progress progress, unsigned threads) {
    try {
        if (!threads || threads > maxDownloadThreads) error("invalid_threads");
        Transfer transfer{url, sha256, total, storage, pause, std::move(progress), prepareSpace, threads};
        return transfer.run(Network(url, threads));
    } catch (fs::filesystem_error const&) {
        error("download_io");
    }
}

} // namespace wsm
