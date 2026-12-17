# Fuzzing

Fuzzing is generally run by [oss-fuzz](https://github.com/google/oss-fuzz).

* Coverage can be viewed at https://oss-fuzz.com/ (search for "fontations")
* Fuzzers are implemented using the [`cargo-fuzz`](https://rust-fuzz.github.io/book/cargo-fuzz.html) crate
* Configuration lives in https://github.com/google/oss-fuzz/tree/master/projects/fontations
  * [build.sh](https://github.com/google/oss-fuzz/blob/master/projects/fontations/build.sh) looks for `target/x86_64-unknown-linux-gnu/release/fuzz_*`, so additional fuzzers can be added to Fontations without touching oss-fuzz every time
  * `build.sh` also controls the test corpus (look for the `git clone` lines)

## Running locally

```shell
# Make sure you have cargo-fuzz and the nightly toolchain
$ cargo install cargo-fuzz
$ rustup install nightly

# Build and run a fuzzer
$ cargo +nightly fuzz build -O --debug-assertions
$ target/x86_64-unknown-linux-gnu/release/fuzz_skrifa
```

## Reproducing a fuzzer issue

1. Download the file from the testcase, e.g. https://oss-fuzz.com/testcase-detail/6213391169945600
1. Build the fuzzers:
   ```shell
   $ cargo +nightly fuzz build -O --debug-assertions
   ```
1. Pass the repro file to the fuzzer:
   ```shell
   $ target/x86_64-unknown-linux-gnu/release/fuzz_skrifa_outline ~/Downloads/clusterfuzz-testcase-minimized-fuzz_skrifa_outline-6213391169945600
   ```
