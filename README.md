[![CI Status](https://github.com/googlefonts/fontations/actions/workflows/rust.yml/badge.svg)](https://github.com/googlefonts/fontations/actions/workflows/rust.yml)
[![Fuzzing Status](https://oss-fuzz-build-logs.storage.googleapis.com/badges/fontations.svg)](https://oss-fuzz-build-logs.storage.googleapis.com/index.html#fontations)



# Fontations

This repo contains a number of production-quality foundational crates
for reading and manipulating OpenType font files. It is motivated by
a desire to have more robust and performant open tools for a variety
of font engineering and production tasks. For an overview of the
motivations, see [googlefonts/oxidize][oxidize].

Fontations is used in [Chromium](https://www.chromium.org), [Skia](https://skia.org),
[Servo](https://github.com/servo/servo),
[HarfRust](https://github.com/harfbuzz/harfrust),
[Typst](https://github.com/typst/typst),
[Slint](https://github.com/slint-ui/slint),
[cosmic-text](https://github.com/pop-os/cosmic-text),
[Resvg](https://github.com/linebender/resvg), and
[egui](https://github.com/emilk/egui).

## Structure

This repo contains five main crates: [`font-types`][], [`read-fonts`][],
[`write-fonts`][], [`skrifa`][], and [`skera`][]:

- [`font-types`][] [![Crates.io](https://img.shields.io/crates/v/font-types.svg)](https://crates.io/crates/font-types) contains common definitions of the core types used in the
  OpenType spec. This is a small crate, and is intended as a basic dependency
  for any project reading or manipulating font data.
- [`read-fonts`][] [![Crates.io](https://img.shields.io/crates/v/read-fonts.svg)](https://crates.io/crates/read-fonts) contains code for parsing and accessing font files. It is
  intended to be a high performance parser, suitable for shaping. In particular
  this means that it performs no allocation and no copying.
- [`write-fonts`][] [![Crates.io](https://img.shields.io/crates/v/write-fonts.svg)](https://crates.io/crates/write-fonts) contains code for modifying and writing font data. It contains
  owned types representing the various tables and records in the specification,
  as well as code for compiling these and writing out font files. It has an
  optional dependency on `read-fonts`, in which case it can also parse font
  data, which can then be modified and written back out to disk.
- [`skrifa`][] [![Crates.io](https://img.shields.io/crates/v/skrifa.svg)](https://crates.io/crates/skrifa) is a mid level library that provides access to various types of
  metadata contained in a font as well as support for loading glyph outlines.
    - It's primary purpose is to replace FreeType in Google applications.
    - See https://developer.chrome.com/blog/memory-safety-fonts
    - It is also used for tasks such as produce assets for https://fonts.google.com/icons
- [`skera`][] [![Crates.io](https://img.shields.io/crates/v/skera.svg)](https://crates.io/crates/skera) is a library and CLI tool for subsetting font files according to provided input (such as Unicode characters, glyph IDs, and layout features).

Other published crates in this workspace:

- [`incremental-font-transfer`][] [![Crates.io](https://img.shields.io/crates/v/incremental-font-transfer.svg)](https://crates.io/crates/incremental-font-transfer) provides a client-side implementation of the [Incremental Font Transfer](https://www.w3.org/TR/IFT/) specification for parsing patch mappings and applying incremental font patches.
- [`shared-brotli-patch-decoder`][] [![Crates.io](https://img.shields.io/crates/v/shared-brotli-patch-decoder.svg)](https://crates.io/crates/shared-brotli-patch-decoder)
- [`font-test-data`][] [![Crates.io](https://img.shields.io/crates/v/font-test-data.svg)](https://crates.io/crates/font-test-data)

## depgraph

Shows the non-dev dependency relationships among the font-related crates in fontations. fontc primarily uses the fontations crates via write-fonts and skrifa.

```mermaid
%% This is a map of non-dev font-related dependencies.
%% See https://mermaid.live/edit for a lightweight editing environment for
%% mermaid diagrams.

graph LR
    %% First we define the nodes and give them short descriptions.
    %% We group them into subgraphs by repo so that the visual layout
    %% maps to the source layout, as this is intended for contributors.
    %% https://github.com/googlefonts/fontations
    subgraph fontations[fontations repo]
        fauntlet[fauntlet\ncompares Skrifa & freetype]
        font-types[font-types\ndefinitions of types\nfrom OpenType and a bit more]
        incremental-font-transfer[incremental-font-transfer\nclient side IFT patch application]
        read-fonts[read-fonts\nparses and reads OpenType fonts]
        skera[skera\nsubsetting\ncreate font subsets]
        skrifa[skrifa\nhigher level lib\nfor reading OpenType fonts]
        write-fonts[write-fonts\ncreates and edits font-files]
    end

    %% https://github.com/linebender/kurbo
    kurbo[kurbo\n2d curves lib]
    %% https://github.com/linebender/norad
    norad[norad\nhandles Unified Font Object files]
    %% https://github.com/PistonDevelopers/freetype-rs
    freetype-rs[freetype-rs\nbindings for the FreeType library]

    %% Now define the edges.
    %% Up to date as of June 2026
    %% Can be updated by inspecting all Cargo.toml files.
    fauntlet --> skrifa
    fauntlet --> freetype-rs
    read-fonts --> font-types
    skrifa --> read-fonts
    write-fonts --> font-types
    write-fonts --> read-fonts
    write-fonts --> kurbo
    norad --> kurbo
    skera --> skrifa
    skera --> write-fonts
    incremental-font-transfer --> font-types
    incremental-font-transfer --> read-fonts
    incremental-font-transfer --> skrifa
    incremental-font-transfer --> write-fonts
    incremental-font-transfer --> skera
```

## codegen

Much of the code in the `read-fonts` and `write-fonts` crate is generated
automatically. Code generation is performed by the `font-codegen` crate. For an
overview of what we generate and how it works, see the [codegen-tour][]. For an
overview of how to use the `font-codegen` crate, see the readme at
[`font-codegen/README.md`][codegen-readme].

## Fuzzing

See [`fuzz/README.md`][fuzzing-docs] for fuzzing details and instructions on
reproducing fuzzer issues.

## Performance

Many of the crates provide benchmark suites under a `benches/` directory. Use
them to guide optimization, but be aware of:

- Noise due to background processes or non-deterministic CPU frequency scaling.
- Duration: running an entire benchmark suite may take a while.

### Harfbuzz

https://github.com/harfbuzz/harfbuzz/blob/main/perf/README.md has instructions
on running harfbuzz benchmarks, including against Fontations.

## Contributing

We have included a few git hooks that you may choose to use to ensure that
patches will pass CI; these are in `resources/githooks`.

If you would like to have these run automatically when you commit or push
changes, you can set this as your git hooksPath:

```sh
git config core.hooksPath "./resources/githooks"
```

**note**: If you wish to use the hooks on macOS, install the gnu coreutils
(`brew install coreutils`, via homebrew.)

## Releasing

See [docs/RELEASE.md][release-docs] for instructions on releasing crates.

## What version is running where?

### Chrome

Look through [commit history][chrome-fontations-rolls] for the latest
Fontations roll.

## Skia build

1. Download Skia https://skia.org/docs/user/download/, including bazelisk
1. `$ bazelisk build --sandbox_base=/dev/shm --with_fontations //tools/viewer
   //tests:FontationsTest` (to build debug, add `-c dbg` after `build`)
   * You should now have executables at `bazel-bin/tests/FontationsTest` and `bazel-bin/tools/viewer/viewer`

### Skia Fontations unit tests

Build as above, then run the executable to run tests:

`$ bazel-bin/tests/FontationsTest`

OR compile and test in one command:

`$ bazelisk  test --sandbox_base=/dev/shm --with_fontations //tests:FontationsTest`

### Skia Fontations GM

Build as above then:

`$ bazel-bin/tools/viewer/viewer --slide GM_typeface_fontations_roboto`

OR build and run in one command:

`$ bazelisk run --sandbox_base=/dev/shm --with_fontations //tools/viewer -- --slide GM_typeface_fontations_roboto`

[codegen-readme]: ./font-codegen/README.md
[`read-fonts`]: ./read-fonts
[`font-types`]: ./font-types
[`write-fonts`]: ./write-fonts
[`skrifa`]: ./skrifa
[`skera`]: ./skera
[`incremental-font-transfer`]: ./incremental-font-transfer
[`shared-brotli-patch-decoder`]: ./shared-brotli-patch-decoder
[`font-test-data`]: ./font-test-data
[oxidize]: https://github.com/googlefonts/oxidize
[codegen-tour]: ./docs/codegen-tour.md
[release-docs]: ./docs/RELEASE.md
[fuzzing-docs]: ./fuzz/README.md
[chrome-fontations-rolls]: https://chromium-review.googlesource.com/q/status:merged+project:chromium/src+f:Cargo.lock+%28f:read_fonts+OR+f:skrifa+OR+f:incremental_font_transfer+OR+f:skera+OR+f:font_types+OR+f:write_fonts+OR+f:shared_brotli_patch_decoder%29
