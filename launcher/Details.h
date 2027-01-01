#pragma once
#include "Ui.h"

namespace ui {
using Saved = std::function<void(JsonObject const&)>;
using Closed = std::function<void()>;

Window editInstance(Window const& launcher, JsonObject const& instance, Saved saved, Closed closed);
hstring gibibytes(uint64_t bytes);
}
