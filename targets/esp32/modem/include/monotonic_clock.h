#pragma once

#include <cstdint>

class MonotonicMicros {
 public:
  std::uint64_t update(std::uint32_t current) {
    if (current < last_) epoch_ += std::uint64_t{1} << 32U;
    last_ = current;
    return epoch_ + current;
  }

 private:
  std::uint32_t last_ = 0;
  std::uint64_t epoch_ = 0;
};
