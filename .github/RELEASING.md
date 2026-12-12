# CI and releases

The CI workflow runs `make test` on pushes and pull requests. It uses Debian
Trixie and the Proxmox development and PVE repositories for the packaged Cargo
dependencies and regression-test tools.

Push a stable tag such as `v0.8.0`, matching the version in `Cargo.toml`, to
build the two user-facing Linux x86_64 binaries after the tests pass. Other
tags, including prerelease tags, run tests but do not stage a release. A
version mismatch fails the workflow.

The workflow creates a **draft** GitHub Release with a tarball and SHA256SUMS.
Review the draft and publish it manually. The binaries are dynamically linked
against the Debian Trixie build environment; compatible runtime libraries and
other system configuration are required. They are not Debian packages or
portable static binaries. The archive includes build and linkage information.

An existing release is never replaced. If a failed run leaves an incomplete
draft, inspect and remove that draft manually before rerunning the release job.
Do not remove a published release to retry the workflow.
