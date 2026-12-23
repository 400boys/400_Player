# Local patches to oxideav-speex 0.0.12

Upstream: https://github.com/OxideAV/oxideav-speex (MIT). Vendored without tests, examples and fixtures.

1. `src/wideband_decoder.rs`: the narrowband layer of a wideband / ultra-wideband stream now uses the
   narrowband output high-pass (`NB_OUTPUT_HIGHPASS`, libspeex set 1) instead of
   `WB_LOW_BAND_OUTPUT_HIGHPASS` (set 3). libspeex decodes the low band with its narrowband mode; set 3 belongs to the
   high-band codec. Measured against ffmpeg 6.1.1 + libspeex on pink noise at 16 kHz.
