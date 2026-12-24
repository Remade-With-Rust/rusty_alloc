# windows-heap: against the Windows heap, on a real program

The **Windows** row of the README's comparison table. The program is
fast-decomp at `b64727a`, a third-party threaded Rust decompiler (MIT, by
DimitriFourny), run over the Windows executables of ninja 1.12.1,
OpenTTD 14.1 and the Godot 4.3 editor. It does not build those programs: it
reads their `.exe` files. `ab.py` downloads them and checks their hashes.

fast-decomp's repository was not publicly reachable on 2026-12-23, so you need
a checkout of your own. Any threaded Rust program with a `bench FILE --json`
of the same shape will do for a comparison of your own.

```sh
cd fast-decomp && git checkout b64727a
git apply PATH/TO/rusty_alloc/bench/windows-heap/fast-decomp.patch   # adds the feature below
cargo build --release -p fd-cli                        # the Windows heap
cp target/release/fast-decomp.exe ../system.exe
cargo build --release -p fd-cli --features rusty-alloc \
  --config 'patch.crates-io.rusty_alloc-api.path="PATH/TO/rusty_alloc/crates/rusty_alloc_api"'
cp target/release/fast-decomp.exe ../ra.exe
# If Cargo.lock already names a rusty_alloc-api, run `cargo update` for it with the
# same --config first: a locked version wins and the patch is silently unused.
python ab.py ../corpus 7 system=../system.exe ra=../ra.exe system-b=../system.exe
```

Read `system-b` first: it is the same executable as `system`, so its ratio is
what this machine's noise looks like today.
