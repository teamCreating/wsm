#pragma once
#include <cstdint>
#include <filesystem>
#include <string>

namespace ui {
// Only numeric observations from the host cross this boundary. No guest logs,
// command lines, input events, file contents or screen pixels are persisted.
struct SessionLog {
    uint64_t boot{}, elapsed{}, firstFrame{};
    uint32_t width{}, height{}, scale{};

    bool write(std::filesystem::path const& instance, bool rotate) const noexcept;
};

bool saveFile(std::filesystem::path const& path, std::string const& bytes);
}
