# easypp

Build and run small C and C++ projects on Linux without writing a build file.
Put executables in `src/bin`, libraries in `src/libs`, and tests in `src/tests`.

```sh
easypp new hello
cd hello
easypp run
easypp test
```

Use `easypp new .` to start in the current directory. Browse the catalog with
`easypp new --list` and create an example with `easypp new --example desktop/qt/qt-tasks`.

With Doxygen installed, `easypp doc` turns C and C++ comments into
[API documentation](docs/build.md#c-and-c-api-documentation) in `build/doc/html/`.
For C++ projects using [MrDocs](docs/build.md#mrdocs), run `easypp doc --config docs/mrdocs.yml`.

An optional `easypp.conf` can set the project version for installed
libraries. Easypp also reads a project `.env` and accepts alternate
environment settings with `--env FILE`. Unique command prefixes work
(`easypp r` runs `run`), and `easypp completions <shell>` (bash, zsh, fish,
elvish, powershell) prints a completion script for tab completion.

[Release downloads and support](docs/releasing.md) ·
[Install easypp from source](docs/development.md#building-easypp) ·
[Build your first project](docs/getting-started.md#your-first-assignment) ·
[Browse the examples](https://github.com/tcanabrava/easypp-examples)

macOS with Apple Clang and Windows with MSYS2 UCRT64 GCC have experimental
support for the basic C and C++ workflow. See the
[toolchain setup](docs/development.md#experimental-macos-and-windows-support).

## External libraries

Include a library's header and easypp looks up the compiler and linker flags
it needs. It can use system libraries through pkg-config, build vendored
sources, and install dependencies declared by Conan, vcpkg, or Spack. For Qt and KDE
projects, it also runs the code generators those projects need.

See the [Conan example](https://github.com/tcanabrava/easypp-examples/tree/main/default/conan/conan-json/) for a small project using zlib,
nlohmann/json, and GoogleTest together.

## Batch experiments on Linux

Run `easypp jobs submit --release` for a background job or add `--array 0-9%2`
for ten runs with up to two active at once. Compatible tasks share a verified
input snapshot and a single executable. Each has a private output directory. Use [`easypp jobs ID --json`](docs/experiments.md)
to inspect the inputs, toolchain, results and resource usage.
Identical inputs, executables and project libraries are shared across submissions. Run
[`easypp jobs --storage`](docs/experiments.md#measuring-and-reclaiming-space)
to measure disk use and `easypp jobs clean --dry-run` to preview cleanup.
Use [`easypp jobs archive ID`](docs/experiments.md#archiving-finished-experiments)
to save a finished submission in one compressed file and `easypp jobs restore FILE`
to inspect it in another checkout.

## On a cluster

Easypp can find and load missing libraries through Lmod and, when there is a
unique compatible recipe, provision a missing package through EasyBuild.
Inside a Slurm allocation, `easypp run` builds once on a compute task and
launches MPI programs across the allocated ranks. From a Linux login node,
[`easypp jobs submit --backend slurm`](docs/hpc.md#slurm-batch-jobs) queues
the same build and run.

The [spectral heat diffusion example](https://github.com/tcanabrava/easypp-examples/tree/main/hpc/mpi/hpc-spectral/) uses MPI, FFTW,
HDF5, and xxHash. The [distributed Mandelbrot example](https://github.com/tcanabrava/easypp-examples/tree/main/hpc/cuda/hpc-fractal/)
combines MPI, OpenMP, and CUDA.

## Documentation

- [Builds, dependencies, and installation](docs/build.md)
- [Qt, KDE Frameworks, and GLib](docs/desktop.md)
- [CUDA, MPI, and Slurm](docs/hpc.md)
- [Firmware, Linux kernel modules, and QEMU](docs/platforms.md)

[All guides and contributor resources](docs/README.md)

To run via Nix:

```bash
nix run github:tcanabrava/easypp
# --- or ---
nix run github:tcanabrava/easypp -- [OPTIONS]
```

## License

Easypp and its original examples are available under the [MIT License](LICENSE).
The kernel dice module also offers GPL-2.0-only as an alternative.

The imported examples retain their upstream licenses. See the notices for
[KMines](https://github.com/tcanabrava/easypp-examples/tree/main/desktop/kf6/kmines/LICENSES) and [VTE](https://github.com/tcanabrava/easypp-examples/tree/main/desktop/gtk/vte/COPYING.README).
