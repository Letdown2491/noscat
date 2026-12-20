# noscat-fips-core

[Noscat](https://github.com/Letdown2491/noscat)'s copy of [`nvpn-fips-core`](https://crates.io/crates/nvpn-fips-core) 0.4.124, the core of the FIPS mesh, with fixes that its authors have not released yet. The [list of changes](https://github.com/Letdown2491/noscat/blob/main/third_party/README.md) says what each one is for.

This is not an official FIPS package, and it goes away once a FIPS release has the fixes. Unless you are building Noscat, use the original:

- [FIPS](https://github.com/jmcorgan/fips), by Johnathan Corgan
- [The Nostr VPN implementation](https://github.com/mmalmi/fips) this copy comes from

The Rust library is named `fips_core`, as in the original. MIT licensed, like the original.
