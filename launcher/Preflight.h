#pragma once

#include <filesystem>
#include <stdexcept>

namespace wsm {

// Shared by first-run checks and the final handoff to Wsm.Guest.
inline void requireComponents(std::filesystem::path const& folder) {
    for (auto file : {L"Wsm.Guest.exe", L"wsm_host.dll", L"wsm.exe", L"wsm_reims.dll",
                      L"GPUBundles\\reims-graphics.bundle\\Contents\\Info.plist",
                      L"GPUBundles\\reims-graphics.bundle\\Contents\\MacOS\\reims-graphics",
                      L"GPUBundles\\reims-graphics.bundle\\Contents\\Resources\\wire-version-3"}) {
        std::error_code error;
        if (!std::filesystem::is_regular_file(folder / file, error))
            throw std::runtime_error("components_missing");
    }
}

void preflight(bool download);

} // namespace wsm
