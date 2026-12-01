# Local patches to oxideav-speex 0.0.12

Upstream: https://github.com/OxideAV/oxideav-speex (MIT). Vendored without tests, examples and fixtures.

1. `src/wideband_decoder.rs`: the narrowband layer of a wideband / ultra-wideband stream now uses the
   narrowband output high-pass (`NB_OUTPUT_HIGHPASS`, libspeex set 1) instead of
   `WB_LOW_BAND_OUTPUT_HIGHPASS` (set 3). libspeex decodes the low band with its narrowband mode; set 3 belongs to the
   high-band codec. Measured against ffmpeg 6.1.1 + libspeex on pink noise at 16 kHz.

2. `src/narrowband_decoder.rs`: clamp the adaptive-codebook pitch prediction `p[n]` to `[-32768.0, 32767.0]`
   before adding the innovation contribution `c`, preventing runaway excitation resonance across consecutive
   high-gain pitch subframes (observed up to +/-123k float excursion without saturation, matching libspeex's
   16-bit bounded pitch predictor while preserving full-precision float output on normal frames).
