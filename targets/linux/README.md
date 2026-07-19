# Linux target

This target will host the Rust adapter for Raspberry Pi plus a raw-SPI SX1262
board.

Keep GPIO numbering, SPI devices, IRQ capture, clock integration, and process
lifecycle here. The safe protocol core remains in `crates/tmr-core`; only the
narrow radio interface knows about Linux SPI/GPIO.

No Pi model or HAT is assumed yet.
