#pragma once
#include "Ui.h"
#include <filesystem>
#include <future>

namespace ui {
// Only numeric observations from the host cross this boundary. No guest logs,
// command lines, input events, file contents or screen pixels are persisted.
struct SessionLog {
    uint64_t boot{}, elapsed{}, firstFrame{};
    uint32_t width{}, height{}, scale{}, setup{};
    int exitCode{-1};

    static SessionLog read(std::filesystem::path const& instance) noexcept;
    bool dismissed(std::filesystem::path const& instance) const noexcept;
    bool dismiss(std::filesystem::path const& instance) const noexcept;
    bool write(std::filesystem::path const& instance, bool rotate) const noexcept;
    hstring describe() const;
};

bool saveFile(std::filesystem::path const& path, std::string const& bytes);
}
