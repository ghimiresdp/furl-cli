# CONTRIBUTING GUIDELINES

Thanks for your interest in contributing! We'd love to have your help improving
this project.

## Getting Started

> [!IMPORTANT]
> We ask that you follow the Conventional Commits specification for commit
> messages. Check out [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/#summary)
> to learn more.
>
> Here are some examples:
>
> - `feat(cli): add --timeout option to set request timeout`
> - `fix(download): retry on 429 Too Many Requests with backoff`
> - `docs(readme): update usage examples for subcommands`
> - `style: apply rustfmt formatting (no behavior change)`

Want to contribute? Just fork the project and follow these steps:

1. Fork the Project
2. Create your Feature Branch (`git checkout -b feature/AmazingFeature`)
3. Commit your Changes (`git commit -m 'feat(topic): Add some AmazingFeature'`)`
4. Push to the Branch (`git push origin feature/AmazingFeature`)
5. Open a Pull Request

### Testing

There are two kinds of tests:

| What                     | Command                   | Needs          | Runs in CI |
| ------------------------ | ------------------------- | -------------- | ---------- |
| Test suite               | `cargo test --workspace`  | Rust only      | yes        |
| Basic Auth end-to-end    | `./e2e-basic-auth.sh`     | Docker, curl   | no         |

**Test suite.** Unit tests and integration tests for every crate, including
Basic Auth tests that run against an in-process HTTP server, so no network or
Docker is needed. Run it before every PR; CI also runs `cargo fmt --check` and
`cargo clippy -- -D warnings`.

**Basic Auth end-to-end check.** `./e2e-basic-auth.sh` (from the repository
root) tests the real `furl` binary against a real nginx server that requires
Basic Auth. It builds furl, starts the server from
[docker-compose.yml](docker-compose.yml) if it isn't running, then downloads
files from 0 B to 512 MB and verifies their checksums, including multi-chunk
downloads. It also checks that wrong or missing credentials are rejected.
Run it when you change authentication, request handling, or chunked
downloads. The server stays up for faster reruns; stop it with
`docker compose down -v`. See [docker/basic-auth](docker/basic-auth/README.md)
for the credentials, test files and options.

### Submitting a Pull Request

Before submitting your PR, make sure your branch is up to date with the base
branch and that there are no merge conflicts.

- Go to your forked repository on GitHub
- Update your main branch to match the latest upstream changes
- Create a new branch for your changes
- Submit a PR with a clear title and description
- You can use the template at `.github/PULL_REQUEST_TEMPLATE.md` as a guide

## Releasing

For maintainers. `furl-cli` and `furl-core` have separate versions. A release is
named after the version of `furl-cli`.

1. Raise the versions on a new branch. This needs
   [cargo-workspaces](https://crates.io/crates/cargo-workspaces), which asks for
   the new version of each crate that changed since the last release and commits
   the result:

   ```shell
   git switch -c release/0.11.0
   cargo ws version --allow-branch 'release/*' --no-git-tag --no-git-push
   ```

   Open a PR for the branch. It builds the binaries for every platform, and
   fails if `furl-core` changed but kept its version. Merge it into `main`.
2. Tag the merged commit and push the tag:

   ```shell
   git switch main && git pull
   git tag v0.11.0
   git push origin v0.11.0
   ```

The [release workflow](.github/workflows/release.yml) does the rest. It checks
that the tag matches the version, runs the CI checks, builds the binaries,
publishes the crates on crates.io, creates the GitHub release with generated
notes, and runs the install scripts on Linux, macOS and Windows. You can edit
the release notes afterwards.

Nothing is published if a check or a build fails. If a later job fails, fix the
cause and re-run the failed jobs; crates that are already on crates.io are
skipped. A version on crates.io can never be replaced, only yanked.

A tag with a suffix, such as `v0.11.0-rc.1`, becomes a pre-release, which the
install scripts do not pick unless asked.

The workflow signs in to crates.io with
[trusted publishing](https://crates.io/docs/trusted-publishing), so there is no
token to store. Both crates trust the workflow file `release.yml` in this
repository, so renaming it means changing that on crates.io too.

## Code of Conduct

### Purpose

This Code of Conduct sets expectations for how we treat each other in this
community. We're committed to creating a welcoming, inclusive, and respectful
space where everyone feels comfortable contributing.

### What We Expect

Help us keep this community positive and collaborative by:

- Being respectful and professional with everyone
- Welcoming different perspectives and backgrounds
- Giving constructive feedback focused on ideas, not people
- Being open to feedback and learning from mistakes
- Helping each other and sharing knowledge freely

### Behavior We Don't Tolerate

We take these issues seriously and project maintainers will address them:

- Harassment, bullying, threats, or abusive language of any kind
- Hate speech or dehumanizing comments based on who someone is
- Personal attacks, doxxing, or sharing someone's private information
- Taking credit for someone else's work

If you witness or experience any of these issues, please reach out to the
maintainers so we can address it promptly.

> [!IMPORTANT]
> This Code of Conduct is a living document and may be updated as needed.

## Licensing

When you submit a contribution, you're agreeing to license it under the
[Apache License](LICENSE). If you have questions or need a different licensing
arrangement, please open an issue or reach out to the maintainers first.
