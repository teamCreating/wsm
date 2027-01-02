#pragma once

#include <windows.h>
#include <cstdint>
#include <functional>
#include <memory>
#include <optional>
#include <span>
#include <string>

namespace wsm {

// Runs synchronously on a worker. Callbacks receive complete UTF-8 JSON lines.
std::string request(std::string const& json,
                    std::function<void(std::string const&)> progress = {});

struct Guest {
    std::wstring id, name, runtimeId, runtime, data, dataKey;
};

inline constexpr uint32_t previewWidth = 480, previewHeight = 270;
inline constexpr size_t previewBytes = previewWidth * previewHeight * 4;

// Session liveness is determined by the process handle, never by this snapshot.
struct SessionProgress {
    uint64_t revision{};
    uint32_t reserved{}; // Preserve the protocol 3 offset of presented.
    bool presented{};
};

struct Session {
    Session() noexcept;
    ~Session();
    Session(Session&&) noexcept;
    Session& operator=(Session&&) noexcept;

    void start(Guest const&); // Worker thread. Reuses a live guest if present.
    bool reconnect(Guest const&) noexcept;
    std::optional<DWORD> exitCode() const noexcept;
    bool hasWindow() const noexcept;
    std::optional<SessionProgress> progress() const noexcept;
    bool activate() const noexcept;
    void rename(std::wstring const&) const noexcept;
    void subscribe(bool enabled) noexcept;
    // Poll while visible. Only a new, complete frame returns true.
    bool preview(std::span<uint8_t> bgra) noexcept;

private:
    struct State;
    std::unique_ptr<State> state;
};

struct GuestCommand {
    std::wstring name;
    bool activate{}, refresh{}, preview{}, forceFrame{};
};

struct GuestChannel {
    GuestChannel();
    ~GuestChannel();
    void attach(HWND hwnd);
    void progress(SessionProgress value) noexcept;
    GuestCommand poll();
    bool publish(std::span<uint8_t const> bgra) noexcept;

private:
    struct State;
    std::unique_ptr<State> state;
};

bool openLauncher(bool edit) noexcept;

struct LauncherCommand {
    std::wstring id;
    bool edit{}, show{};
};

struct LauncherChannel {
    LauncherChannel();
    ~LauncherChannel();
    bool primary() const noexcept;
    LauncherCommand poll();

private:
    struct State;
    std::unique_ptr<State> state;
};

} // namespace wsm
