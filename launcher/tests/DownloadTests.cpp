// Compile as a standalone test. The transport below only returns in-memory
// responses, exercising the same range, persistence and SHA-256 paths.
#include "../Download.cpp"
#include <iostream>

namespace wsm {
namespace {
constexpr uint64_t length = chunk + 17;
constexpr wchar_t digest[] = L"50a7e84f67381aefa3b6a5e0a2e7e0960707f26fb25708234a0088b27df46f41";
constexpr wchar_t url[] = L"https://updates.cdn-apple.com/fixture.ipsw";

void check(bool condition) {
    if (!condition) throw std::runtime_error("failed check");
}

void expect(char const* code, auto action) {
    try { action(); }
    catch (std::runtime_error const& e) {
        if (std::string_view(e.what()) == code) return;
        throw;
    }
    throw std::runtime_error("missing error");
}

struct Body {
    Headers headers;
    uint64_t left;
    uint8_t value;

    DWORD read(uint8_t* bytes, DWORD count) {
        auto n = static_cast<DWORD>(std::min<uint64_t>({left, count, 70003}));
        memset(bytes, value, n);
        left -= n;
        return n;
    }
};

struct Fake {
    std::wstring etag = L"\"v1\"";
    bool full{}, wrongRange{}, shortBody{}, corrupt{};
    std::atomic_bool* pauseOnFull{};
    mutable std::atomic_int probes{}, first{}, last{}, whole{};

    Body get(uint64_t start, uint64_t end, std::wstring const& match, bool ranged) const {
        if (!ranged || full) {
            ++whole;
            if (pauseOnFull) *pauseOnFull = true;
            return {{200, std::to_wstring(length), {}, etag}, length, 0};
        }
        if (end == 0) ++probes;
        else {
            check(match == etag);
            if (start == 0) ++first;
            else ++last;
        }
        auto count = end - start + 1;
        auto actual = wrongRange && end != 0 ? start + 1 : start;
        auto range = L"bytes " + std::to_wstring(actual) + L"-" + std::to_wstring(end) +
                     L"/" + std::to_wstring(length);
        return {{206, std::to_wstring(count), range, etag},
                count - (shortBody && start != 0), static_cast<uint8_t>(corrupt)};
    }
};

void checkNetworkPause() {
    using namespace std::chrono_literals;
    std::atomic_bool paused{};
    RequestState state;
    auto context = reinterpret_cast<DWORD_PTR>(&state);
    RequestState::notify(nullptr, context, WINHTTP_CALLBACK_STATUS_READ_COMPLETE, nullptr, 123);
    check(state.wait(TRUE, WINHTTP_CALLBACK_STATUS_READ_COMPLETE, paused) == 123);
    RequestState::notify(nullptr, context, WINHTTP_CALLBACK_STATUS_REQUEST_ERROR, nullptr, 0);
    expect("download_network", [&] { state.wait(TRUE, WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE, paused); });

    // A server that stops responding must not delay pause until its timeout.
    auto blocked = std::async(std::launch::async, [&] {
        expect("download_paused", [&] { state.wait(TRUE, WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE, paused); });
    });
    check(blocked.wait_for(20ms) == std::future_status::timeout);
    paused = true;
    if (blocked.wait_for(1s) != std::future_status::ready) {
        RequestState::notify(nullptr, context, WINHTTP_CALLBACK_STATUS_REQUEST_ERROR, nullptr, 0);
        check(false);
    }
    blocked.get();
}

// Fail the first batch before committing any bytes. All launched requests
// finish before Transfer returns, so this also checks the concurrency limit.
struct FirstBatch {
    static constexpr uint64_t total = (maxDownloadThreads + 1) * chunk;
    mutable std::atomic_uint requests{};

    Body get(uint64_t start, uint64_t end, std::wstring const&, bool ranged) const {
        check(ranged);
        if (!end) return {{206, L"1", L"bytes 0-0/" + std::to_wstring(total), {}}, 1, 0};
        check(start % chunk == 0 && end == start + chunk - 1);
        ++requests;
        error("download_network");
    }
};

void runTests(fs::path const& root) {
    checkNetworkPause();
    for (auto invalid : {L"http://updates.cdn-apple.com/f", L"//elsewhere/f",
                         L"https://updates.cdn-apple.com.invalid/f", L"/x\r\nRange: bytes=0-1",
                         L"https://u@updates.cdn-apple.com/f", L"https://updates.cdn-apple.com\\@host/f"})
        expect("download_source", [=] { pathFor(invalid); });
    check(pathFor(url) == L"/fixture.ipsw" && pathFor(L"/ok") == L"/ok");
    check(strong(L"\"v1\"") && !strong(L"W/\"v1\"") && !strong(L"\"v1\r\n\""));

    auto downloadDir = root / L"Downloads" / digest;
    auto result = downloadDir / L"firmware.ipsw";
    auto partial = downloadDir / L"firmware.part";
    std::atomic_bool paused{};
    for (unsigned threads : {1u, 6u, 16u}) {
        FirstBatch batch;
        Transfer test{url, digest, FirstBatch::total, root, paused, {}, 0};
        if (threads != 6) test.parallel = threads;
        expect("download_network", [&] { test.run(batch); });
        check(batch.requests == threads);
    }
    for (unsigned threads : {0u, 17u}) {
        expect("invalid_threads", [&] { download(url, digest, length, root.wstring(), paused, {}, threads); });
    }
    auto transfer = [&](Fake const& fake, Progress progress = {}) {
        return Transfer{url, digest, length, root, paused, std::move(progress), 0}.run(fake);
    };
    auto pauseHalf = [&](Fake const& fake) {
        expect("download_paused", [&] {
            transfer(fake, [&](uint64_t done, uint64_t total) {
                check(total == length && done <= total);
                paused = done == chunk;
            });
        });
        paused = false;
        check(!fs::exists(result) && fs::file_size(partial) == chunk);
        // Simulate a crash after more bytes reached disk but before commit.
        fs::resize_file(partial, length);
    };

    pauseHalf(Fake{});
    // Pausing on a full-response fallback must preserve the original prefix.
    Fake fallback;
    fallback.wrongRange = true;
    fallback.pauseOnFull = &paused;
    expect("download_paused", [&] { transfer(fallback); });
    check(fallback.probes == 2 && fallback.whole == 1 && fs::file_size(partial) == chunk);
    paused = false;
    Fake resumed;
    check(transfer(resumed) == result.wstring());
    check(resumed.first == 0 && resumed.last == 1 && fs::file_size(result) == length);
    Fake cached;
    transfer(cached);
    check(cached.probes == 0 && cached.whole == 0);
    fs::remove(result);

    // Pausing as the last range lands leaves a complete but unpublished file.
    // Resume checks its hash without fetching the same bytes again.
    expect("download_paused", [&] {
        transfer(Fake{}, [&](uint64_t done, uint64_t all) { if (done == all) paused = true; });
    });
    check(!fs::exists(result) && fs::file_size(partial) == length);
    paused = false;
    Fake complete;
    check(transfer(complete) == result.wstring());
    check(complete.probes == 0 && complete.whole == 0);
    fs::remove(result);

    pauseHalf(Fake{});
    Fake changed;
    changed.etag = L"\"v2\"";
    transfer(changed);
    check(changed.first == 1 && changed.last == 1);
    fs::remove(result);

    pauseHalf(Fake{});
    Fake noRange;
    noRange.full = true;
    transfer(noRange);
    check(noRange.whole == 1 && fs::file_size(result) == length);
    fs::remove(result);

    Fake invalidRange;
    invalidRange.wrongRange = true;
    transfer(invalidRange);
    check(invalidRange.probes == 2 && invalidRange.whole == 1);
    fs::remove(result);

    Fake interrupted;
    interrupted.shortBody = true;
    expect("download_network", [&] { transfer(interrupted); });
    check(!fs::exists(result) && fs::file_size(partial) == chunk);
    Fake invalidHash;
    invalidHash.corrupt = true;
    expect("hash_mismatch", [&] { transfer(invalidHash); });
    check(!fs::exists(partial) && !fs::exists(result));
    {
        auto locked = openFile(downloadDir / L"download.lock", true);
        expect("download_busy", [&] { transfer(Fake{}); });
    }
    expect("no_space", [&] { space(downloadDir, UINT64_MAX, 1); });
}
} // namespace
} // namespace wsm

int wmain() try {
    auto root = std::filesystem::current_path() / L"target" / L"process-tests" /
        (L"download-" + std::to_wstring(GetTickCount64()) + L"-" + std::to_wstring(GetCurrentProcessId()));
    if (!std::filesystem::create_directories(root)) return 1;
    wsm::runTests(root);
    auto dir = root / L"Downloads" / wsm::digest;
    for (auto const& file : std::filesystem::directory_iterator(dir)) std::filesystem::remove(file.path());
    std::filesystem::remove(dir);
    std::filesystem::remove(root / L"Downloads");
    std::filesystem::remove(root);
    std::cout << "Download tests passed\n";
    return 0;
} catch (std::exception const& e) {
    std::cerr << e.what() << " (Win32 " << GetLastError() << ")\n";
    return 1;
}
