# libtimewarp

libtimewarp virtualizes a program's time without requiring the binary to be re-compiled,
instrumented, or otherwise changed. It runs on Linux, macOS, and FreeBSD (`x86-64` and
`aarch64`) and supports Go executables.

- Set the time, change how fast it passes, or freeze it.
- Change the clock of a running program from another terminal.
- Configure the wall, monotonic, and CPU clocks independently.

The **[User Guide](https://mdspan.github.io/test-library/)** covers installation, configuration,
and live control.

## License

MIT. See [LICENSE](LICENSE).
