# Changelog

All notable changes to this project are documented here. The format is based
on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Entries are generated from commit messages by release-plz; see AGENTS.md
"Versioning and releases".

## [Unreleased]

## [0.3.0](https://github.com/dyeoh/gnerkulfloot/compare/v0.2.0...v0.3.0) - 2026-12-26

### Added

- *(tax)* [**breaking**] accept only known states in tax rules, zones and checkout ([#22](https://github.com/dyeoh/gnerkulfloot/pull/22))

## [0.2.0](https://github.com/dyeoh/gnerkulfloot/compare/v0.1.2...v0.2.0) - 2026-12-25

### Added

- *(deploy)* run the shop on Kubernetes ([#7](https://github.com/dyeoh/gnerkulfloot/pull/7))
- *(shipping)* [**breaking**] EasyParcel, pickup, and orders priced and booked as parcels ([#6](https://github.com/dyeoh/gnerkulfloot/pull/6))
- *(auth)* [**breaking**] sign in with Google, Apple, GitHub or any OpenID Connect provider ([#5](https://github.com/dyeoh/gnerkulfloot/pull/5))

### Build

- *(lint)* adopt clippy pedantic and require docs on public items ([#16](https://github.com/dyeoh/gnerkulfloot/pull/16))
- *(deps)* upgrade all dependencies and raise rust-version to 1.95 ([#14](https://github.com/dyeoh/gnerkulfloot/pull/14))

### Changed

- *(shipping)* name the unpaid status with OrderStatus::as_str ([#20](https://github.com/dyeoh/gnerkulfloot/pull/20))
- split config by section and enforce the source layout ([#17](https://github.com/dyeoh/gnerkulfloot/pull/17))

### Fixed

- *(payments)* [**breaking**] refuse to mark a lapsed order paid when its stock sold out ([#21](https://github.com/dyeoh/gnerkulfloot/pull/21))
- *(payments)* flag orders whose payment currency can't be read ([#19](https://github.com/dyeoh/gnerkulfloot/pull/19))
- *(jobs)* claim one job at a time so a slow batch can't run jobs twice ([#13](https://github.com/dyeoh/gnerkulfloot/pull/13))
- *(mail)* give up on an SMTP send that takes too long ([#12](https://github.com/dyeoh/gnerkulfloot/pull/12))
- *(shipping)* add a parcel once when the request is retried ([#11](https://github.com/dyeoh/gnerkulfloot/pull/11))
- *(shipping)* keep bookings and payments right when answers are lost or repeated ([#9](https://github.com/dyeoh/gnerkulfloot/pull/9))

## [0.1.2](https://github.com/dyeoh/gnerkulfloot/compare/v0.1.1...v0.1.2) - 2026-10-10

### Added

- *(orders)* let staff mark paid orders as sent ([#3](https://github.com/dyeoh/gnerkulfloot/pull/3))

## [0.1.1](https://github.com/dyeoh/gnerkulfloot/compare/v0.1.0...v0.1.1) - 2026-10-09
