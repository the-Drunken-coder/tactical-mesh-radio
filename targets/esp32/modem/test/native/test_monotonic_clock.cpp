#include "monotonic_clock.h"

#include <cassert>
#include <cstdint>

int main() {
  MonotonicMicros clock;
  assert(clock.update(1'000) == 1'000);
  assert(clock.update(0xffff'fff0U) == 0xffff'fff0ULL);
  assert(clock.update(0x20U) == 0x1'0000'0020ULL);
  assert(clock.update(0xffff'fff0U) == 0x1'ffff'fff0ULL);
  assert(clock.update(0x40U) == 0x2'0000'0040ULL);
}
