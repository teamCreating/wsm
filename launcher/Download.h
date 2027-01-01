#pragma once

#include <atomic>
#include <cstdint>
#include <functional>
#include <string>

namespace wsm {
inline constexpr unsigned defaultDownloadThreads = 6;
inline constexpr unsigned maxDownloadThreads = 16;
inline constexpr uint64_t prepareSpace = 40ull << 30;

// Runs on a worker. A pause leaves the last committed prefix available to
// the next call. The returned path always passes the supplied SHA-256 check.
std::wstring download(std::wstring const& url, std::wstring const& sha256, uint64_t total,
                      std::wstring const& storage, std::atomic_bool const& pause,
                      std::function<void(uint64_t done, uint64_t total)> progress,
                      unsigned threads = defaultDownloadThreads);

} // namespace wsm
