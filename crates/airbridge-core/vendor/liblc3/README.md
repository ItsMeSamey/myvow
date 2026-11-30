# Google liblc3

VOW builds the Bluetooth LC3 encoder and decoder from [liblc3 v1.1.3](https://github.com/google/liblc3/tree/96a3af0beb5487aca3b98a4b992a539a1f6d80d1). The files in `src` and `include` and the [Apache 2.0 license](../notices/liblc3/LICENSE) are unchanged from that commit. VOW builds the 12 C units listed in upstream’s `src/meson.build` with `LC3_PLUS=0` and `LC3_PLUS_HR=0`.

The SHA-256 of the vendored subset is `cd4b54a7429756c18f98ae6266d404bcaa6dca87cf068c0041ff6cac21d85b4b`. To reproduce it, visit the vendored C sources, headers and license in sorted upstream-relative path order (the packaged license maps to upstream `LICENSE`) and hash the concatenation of each relative POSIX path, a zero byte, and its 32-byte SHA-256 digest.
