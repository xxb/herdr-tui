# Changelog

## [0.27.0](https://github.com/xxb/herdr-tui/compare/v0.26.1...v0.27.0) (2026-12-29)


### Features

* **ui:** prefer agent session titles for tab display ([#173](https://github.com/xxb/herdr-tui/issues/173)) ([f765437](https://github.com/xxb/herdr-tui/commit/f76543703e7bfc5d5a6b08a693c4d0da1d6c97d5))

## [0.26.1](https://github.com/xxb/herdr-tui/compare/v0.26.0...v0.26.1) (2026-12-16)


### Bug Fixes

* **input,model:** support virtual-keyboard Enter in prompts and keep active space on new tab ([#168](https://github.com/xxb/herdr-tui/issues/168)) ([3c53433](https://github.com/xxb/herdr-tui/commit/3c53433989e8613a9da768661e7f3f0843c37895))

## [0.26.0](https://github.com/xxb/herdr-tui/compare/v0.25.2...v0.26.0) (2026-12-16)


### Features

* **ui:** remove persistent top-bar help button and bind ^b h ([#165](https://github.com/xxb/herdr-tui/issues/165)) ([7b75bc1](https://github.com/xxb/herdr-tui/commit/7b75bc1fdf93a758874956d05d283ef7e9f68b1a))

## [0.25.2](https://github.com/xxb/herdr-tui/compare/v0.25.1...v0.25.2) (2026-12-14)


### Bug Fixes

* **ui:** force full clear on coalesced same-size SIGWINCH resize ([#162](https://github.com/xxb/herdr-tui/issues/162)) ([d47a84b](https://github.com/xxb/herdr-tui/commit/d47a84b4611d6eababd4b9e1dfd296b388c29786))

## [0.25.1](https://github.com/xxb/herdr-tui/compare/v0.25.0...v0.25.1) (2026-12-12)


### Bug Fixes

* **osc52:** forward active terminal OSC 52 clipboard writes to outer client ([#159](https://github.com/xxb/herdr-tui/issues/159)) ([63ae41e](https://github.com/xxb/herdr-tui/commit/63ae41eb142c15ea0344fe4071fbf53d29e7e2ff))

## [0.25.0](https://github.com/xxb/herdr-tui/compare/v0.24.0...v0.25.0) (2026-12-09)


### Features

* **compact:** trim outer safe-blank padding rows around compacted process blocks ([#155](https://github.com/xxb/herdr-tui/issues/155)) ([7aa707b](https://github.com/xxb/herdr-tui/commit/7aa707bd95d964b46355b5e43f41715ffcf9fe88))


### Bug Fixes

* **ui:** disable outer terminal line wrap (DECAWM) on alternate screen ([#156](https://github.com/xxb/herdr-tui/issues/156)) ([38df1f9](https://github.com/xxb/herdr-tui/commit/38df1f9c5514ab3010b5e0030e99a4190953d6e8))

## [0.24.0](https://github.com/xxb/herdr-tui/compare/v0.23.0...v0.24.0) (2026-12-08)


### Features

* **config:** persist bottom bar toggle (^b u) to config.toml ([#151](https://github.com/xxb/herdr-tui/issues/151)) ([a849498](https://github.com/xxb/herdr-tui/commit/a849498f124268e956b7ba4f1de106872e342a50))

## [0.23.0](https://github.com/xxb/herdr-tui/compare/v0.22.0...v0.23.0) (2026-12-08)


### Features

* **ui:** float bottom-right BOT and Copied pills when bottom bar is hidden ([#148](https://github.com/xxb/herdr-tui/issues/148)) ([b72104e](https://github.com/xxb/herdr-tui/commit/b72104eb0a055ed892851dc27c88912bd97aa5c3))

## [0.22.0](https://github.com/xxb/herdr-tui/compare/v0.21.0...v0.22.0) (2026-12-08)


### Features

* **core:** forward ANTIGRAVITY_MIC env into newly created terminals (Fixes [#145](https://github.com/xxb/herdr-tui/issues/145)) ([#146](https://github.com/xxb/herdr-tui/issues/146)) ([65f2409](https://github.com/xxb/herdr-tui/commit/65f240927f9da7a167f44012dd09b5ad112d0c72))
* **ui:** use smart directory-aware tab display names (Fixes [#142](https://github.com/xxb/herdr-tui/issues/142)) ([#143](https://github.com/xxb/herdr-tui/issues/143)) ([1f371e9](https://github.com/xxb/herdr-tui/commit/1f371e989f473e49464f9803febf2162bf0b2d1d))

## [0.21.0](https://github.com/xxb/herdr-tui/compare/v0.20.0...v0.21.0) (2026-12-08)


### Features

* **ui:** add global bottom status bar toggle (^b u, --no-bottom-bar, ui.bottom_bar) (Fixes [#139](https://github.com/xxb/herdr-tui/issues/139)) ([#140](https://github.com/xxb/herdr-tui/issues/140)) ([2c66e1e](https://github.com/xxb/herdr-tui/commit/2c66e1ed5a7a0784f333037a5f3fb107cc8ca0ca))

## [0.20.0](https://github.com/xxb/herdr-tui/compare/v0.19.1...v0.20.0) (2026-12-08)


### Features

* **usage:** add opt-in Antigravity official title hook snapshot bridge ([#137](https://github.com/xxb/herdr-tui/issues/137)) ([6a79050](https://github.com/xxb/herdr-tui/commit/6a790502cb780b950d84365b53ce10d27c61b07e))

## [0.19.1](https://github.com/xxb/herdr-tui/compare/v0.19.0...v0.19.1) (2026-12-06)


### Bug Fixes

* **keys:** support Kitty/modifyOtherKeys forwarding and legacy C0 Ctrl-digit mapping ([#134](https://github.com/xxb/herdr-tui/issues/134)) ([75877df](https://github.com/xxb/herdr-tui/commit/75877dfb0fcc0cb38521fa2f78fe8aa4c85304a4))

## [0.19.0](https://github.com/xxb/herdr-tui/compare/v0.18.0...v0.19.0) (2026-12-03)


### Features

* **timestamps:** recover resumed conversation timestamps across terminals (Fixes [#130](https://github.com/xxb/herdr-tui/issues/130)) ([#131](https://github.com/xxb/herdr-tui/issues/131)) ([cbb5d5b](https://github.com/xxb/herdr-tui/commit/cbb5d5b1e7215af0068c10e910342348fbfb5b1f))

## [0.18.0](https://github.com/xxb/herdr-tui/compare/v0.17.1...v0.18.0) (2026-12-02)


### Features

* **ui:** add live compact process mode for agent tabs (Fixes [#127](https://github.com/xxb/herdr-tui/issues/127)) ([#128](https://github.com/xxb/herdr-tui/issues/128)) ([cb05a07](https://github.com/xxb/herdr-tui/commit/cb05a07b495ab3c7e441f22af8f5305066e2a49c))

## [0.17.1](https://github.com/xxb/herdr-tui/compare/v0.17.0...v0.17.1) (2026-12-01)


### Bug Fixes

* **timestamps:** strip footer banners below input prompt and use native herdr-core fields ([#125](https://github.com/xxb/herdr-tui/issues/125)) ([118570d](https://github.com/xxb/herdr-tui/commit/118570d9ec0294c37e54db81c48259bec8d0a69c))

## [0.17.0](https://github.com/xxb/herdr-tui/compare/v0.16.0...v0.17.0) (2026-12-01)


### Features

* **ui:** display italic reply timestamps, local context size, and status_ms seeding ([#123](https://github.com/xxb/herdr-tui/issues/123)) ([bdb7fa5](https://github.com/xxb/herdr-tui/commit/bdb7fa5609727b2ab78c515d9ab05e657164466d))
* **ui:** display passive client-side agent reply completion timestamps ([#120](https://github.com/xxb/herdr-tui/issues/120)) ([5ffd7ff](https://github.com/xxb/herdr-tui/commit/5ffd7ff498c899de8731c7fc33ae7266b3d48d96))

## [0.16.0](https://github.com/xxb/herdr-tui/compare/v0.15.0...v0.16.0) (2026-11-26)


### Features

* **usage:** show local-only Antigravity usage across session, 5h, today, 7d, and 30d (Fixes [#114](https://github.com/xxb/herdr-tui/issues/114)) ([#115](https://github.com/xxb/herdr-tui/issues/115)) ([5a2f3c4](https://github.com/xxb/herdr-tui/commit/5a2f3c4d5b20937ea0908e74fcfb2764f8d1ee54))

## [0.15.0](https://github.com/xxb/herdr-tui/compare/v0.14.0...v0.15.0) (2026-11-26)


### Features

* **perf:** lock main-screen PTY height on vertical-only shrink for soft keyboard ([#110](https://github.com/xxb/herdr-tui/issues/110)) ([8296796](https://github.com/xxb/herdr-tui/commit/8296796b723f54900ab4c622419cb3e89d0c6dc4))


### Bug Fixes

* **usage:** switch all agent quota tracking to local-only reads (Fixes [#112](https://github.com/xxb/herdr-tui/issues/112)) ([#113](https://github.com/xxb/herdr-tui/issues/113)) ([a42bd9a](https://github.com/xxb/herdr-tui/commit/a42bd9a3ed1b719b322ba9bbb840ef6239e5cb00))

## [0.14.0](https://github.com/xxb/herdr-tui/compare/v0.13.0...v0.14.0) (2026-11-22)


### Features

* **perf:** absorb burst redraws, debounce PTY resizes, trim attach history, and avoid scroll size reclaim ([#108](https://github.com/xxb/herdr-tui/issues/108)) ([54242c6](https://github.com/xxb/herdr-tui/commit/54242c6b2fe087c3b43b407b89df781fbbb591a1))
* **release:** add prebuilt Linux/macOS binaries and cross-platform installer ([#100](https://github.com/xxb/herdr-tui/issues/100)) ([80c19e4](https://github.com/xxb/herdr-tui/commit/80c19e4de96546bfc8df4d1190f1201c6329a844))


### Bug Fixes

* **cursor:** sync remote resizes, position hidden cursor, buffer mode 2026, and fix VT cursor gaps ([#97](https://github.com/xxb/herdr-tui/issues/97)) ([62c65ab](https://github.com/xxb/herdr-tui/commit/62c65ab8876c09b8f6612e5304d0585ff9caf6ea))
* **release:** switch macOS release runner to macos-latest ([#102](https://github.com/xxb/herdr-tui/issues/102)) ([4bdaf56](https://github.com/xxb/herdr-tui/commit/4bdaf563d62f6766b208585578b39bb6d8d632b6))

## [0.13.0](https://github.com/xxb/herdr-tui/compare/v0.12.0...v0.13.0) (2026-11-19)


### Features

* **reader:** make reader full-screen with semantic divider hierarchy ([#94](https://github.com/xxb/herdr-tui/issues/94)) ([3ae9c9c](https://github.com/xxb/herdr-tui/commit/3ae9c9c6b340cbe70df3e9fd4358a19ec1e3c24d))

## [0.12.0](https://github.com/xxb/herdr-tui/compare/v0.11.0...v0.12.0) (2026-11-19)


### Features

* **osc:** expose focused herdr-core session via OSC 1337 user vars ([#91](https://github.com/xxb/herdr-tui/issues/91)) ([f69e9c2](https://github.com/xxb/herdr-tui/commit/f69e9c2d9331b29d0e69059d19653dcc87f60bc3))

## [0.11.0](https://github.com/xxb/herdr-tui/compare/v0.10.0...v0.11.0) (2026-11-19)


### ⚠ BREAKING CHANGES

* **ui:** Removes `^b B`, Reader `s`/`[ ↗ Native ]`, `OSC 777` reader-open/eink-refresh emitters, and `SHELLDECK_EINK*` environment variable aliases. Configure E-Ink via `-e`/`--eink`/`--eink-color`, `config.toml`, or `HCT_EINK`/`HCT_EINK_COLOR`/`HCT_THEME`/`LC_TERMINAL_PROFILE`/`TERM`.

### Code Refactoring

* **ui:** remove all ShellDeck-specific UI, shortcuts, env vars, and OSC 777 coupling ([#88](https://github.com/xxb/herdr-tui/issues/88)) ([4261d2a](https://github.com/xxb/herdr-tui/commit/4261d2a6cacd7c7eaaad2ecb7e1fa2788747cb5b))

## [0.10.0](https://github.com/xxb/herdr-tui/compare/v0.9.0...v0.10.0) (2026-11-19)


### Features

* **reader:** add unified built-in reader modal with terminal.read and ShellDeck export ([#86](https://github.com/xxb/herdr-tui/issues/86)) ([ae96ed7](https://github.com/xxb/herdr-tui/commit/ae96ed71527d1b44f694a63bfa00b42b81f5f706))
* **ui:** italicize agent process rows in normal mode and detect collapsed action summaries ([#84](https://github.com/xxb/herdr-tui/issues/84)) ([356ea58](https://github.com/xxb/herdr-tui/commit/356ea5846b2c2b3e384f3a7d139d085fc4a3605e))

## [0.9.0](https://github.com/xxb/herdr-tui/compare/v0.8.0...v0.9.0) (2026-11-19)


### ⚠ BREAKING CHANGES

* **ui:** Removed `--light`, `--dark`, `ui.theme`, and the `^b t` shortcut in favor of terminal-native transparent (`Color::Reset`) chrome in Normal mode.

### Features

* **ui:** use transparent line-driven terminal-native chrome in normal mode ([#80](https://github.com/xxb/herdr-tui/issues/80)) ([877d4d2](https://github.com/xxb/herdr-tui/commit/877d4d2a39c685835e22322617a9898db93ae95b)), closes [#79](https://github.com/xxb/herdr-tui/issues/79)

## [0.8.0](https://github.com/xxb/herdr-tui/compare/v0.7.2...v0.8.0) (2026-11-18)


### Features

* **ui:** add light theme with terminal auto-detection and ^b t toggle ([#77](https://github.com/xxb/herdr-tui/issues/77)) ([d63458f](https://github.com/xxb/herdr-tui/commit/d63458f0ef3c70e0e0d7a2efdbe10c7462d19392))

## [0.7.2](https://github.com/xxb/herdr-tui/compare/v0.7.1...v0.7.2) (2026-11-18)


### Bug Fixes

* **nav:** make NextTab and PrevTab linear with trailing TabOverview ([#74](https://github.com/xxb/herdr-tui/issues/74)) ([d63b403](https://github.com/xxb/herdr-tui/commit/d63b403a8beb38a11b73e21e813ae07a2dd2cecc))

## [0.7.1](https://github.com/xxb/herdr-tui/compare/v0.7.0...v0.7.1) (2026-11-18)


### Bug Fixes

* **eink:** align edge [‹]/[›] buttons with linear tab stepping and trailing TabOverview ([#71](https://github.com/xxb/herdr-tui/issues/71)) ([4d810ab](https://github.com/xxb/herdr-tui/commit/4d810ab0e18d8a09e880e50760e76e09fcefe657))

## [0.7.0](https://github.com/xxb/herdr-tui/compare/v0.6.0...v0.7.0) (2026-11-18)


### Features

* **eink:** demote agent thought/tool lines with italic and map edge chevrons to tab switch ([#68](https://github.com/xxb/herdr-tui/issues/68)) ([f65332b](https://github.com/xxb/herdr-tui/commit/f65332bafbe0dac23df176859359aae44a74d50d))

## [0.6.0](https://github.com/xxb/herdr-tui/compare/v0.5.0...v0.6.0) (2026-11-17)


### Features

* **eink:** add Kaleido color E-Ink accent overprint mode (--eink-color) ([#65](https://github.com/xxb/herdr-tui/issues/65)) ([9db83fe](https://github.com/xxb/herdr-tui/commit/9db83fec17bbb35c811f3a190e3deed1084186a6))

## [0.5.0](https://github.com/xxb/herdr-tui/compare/v0.4.0...v0.5.0) (2026-11-17)


### Features

* **eink:** add 3-tier process/body/bold LUT and OSC 777 Book Reader export ([#62](https://github.com/xxb/herdr-tui/issues/62)) ([8739296](https://github.com/xxb/herdr-tui/commit/873929666e8168c3f02002f5b549a970d5e62ff5))
* **eink:** add 300 PPI monochrome mode, agent frame pacing, and page controls ([#60](https://github.com/xxb/herdr-tui/issues/60)) ([5c6bcec](https://github.com/xxb/herdr-tui/commit/5c6bcecfb276fbc6b78077e9e4de72ea691c64b1))

## [0.4.0](https://github.com/xxb/herdr-tui/compare/v0.3.3...v0.4.0) (2026-11-17)


### Features

* **ui:** make horizontal swipe linear with trailing hc-style tab overview ([#57](https://github.com/xxb/herdr-tui/issues/57)) ([0e3df54](https://github.com/xxb/herdr-tui/commit/0e3df549c97d3f16f5591be9e0ac2ec9e63f38cd))

## [0.3.3](https://github.com/xxb/herdr-tui/compare/v0.3.2...v0.3.3) (2026-11-16)


### Bug Fixes

* **ui:** expand top-left Space button hit area without enlarging visual pill ([#54](https://github.com/xxb/herdr-tui/issues/54)) ([8c4134c](https://github.com/xxb/herdr-tui/commit/8c4134c2f6f6fd800ada9af53a51f5f63efe6203))

## [0.3.2](https://github.com/xxb/herdr-tui/compare/v0.3.1...v0.3.2) (2026-11-16)


### Bug Fixes

* **mouse:** prevent vertical scrolling from false-triggering tab switches ([#52](https://github.com/xxb/herdr-tui/issues/52)) ([9a92ba1](https://github.com/xxb/herdr-tui/commit/9a92ba135367169c66cc32e25af3db612991580b))
* **ui:** make VtScreenWidget viewport clamping explicit and tested ([#49](https://github.com/xxb/herdr-tui/issues/49)) ([4149d4e](https://github.com/xxb/herdr-tui/commit/4149d4ec2bbace17abb7e14777e7cb8c264c17ae)), closes [#48](https://github.com/xxb/herdr-tui/issues/48)

## [0.3.1](https://github.com/xxb/herdr-tui/compare/v0.3.0...v0.3.1) (2026-11-15)


### Bug Fixes

* **vt:** emulate CBT, DECAWM (?7l/?7h), deferred-wrap cursor ops, and Mode 2027 widths ([#46](https://github.com/xxb/herdr-tui/issues/46)) ([9ad4545](https://github.com/xxb/herdr-tui/commit/9ad4545ba9b978a78661d7d6a560a539522464d2))

## [0.3.0](https://github.com/xxb/herdr-tui/compare/v0.2.0...v0.3.0) (2026-11-13)


### Features

* **mouse:** support horizontal wheel tab switching with inertia & bleed guards ([#41](https://github.com/xxb/herdr-tui/issues/41)) ([#42](https://github.com/xxb/herdr-tui/issues/42)) ([125f9d8](https://github.com/xxb/herdr-tui/commit/125f9d8ec0e7e9d1b5cf14c36ca24ba4513e8e0e))


### Bug Fixes

* **mouse:** isolate WheelZone scopes and guard SpaceMenu wheel drags & modifiers ([#44](https://github.com/xxb/herdr-tui/issues/44)) ([a57fa5d](https://github.com/xxb/herdr-tui/commit/a57fa5d63bd3b3bf8f9f8a88057d6e3d6930acd8)), closes [#43](https://github.com/xxb/herdr-tui/issues/43)
* **tui:** eliminate detach/re-entry screen artifacts, exit on last tab close, and toggle Space menu with ^b b ([#40](https://github.com/xxb/herdr-tui/issues/40)) ([517c002](https://github.com/xxb/herdr-tui/commit/517c002e95b6b2371b4e09da7780feed4c562b4b))
* **usage:** prevent hung libsecret D-Bus calls from wedging agent quota bar ([#37](https://github.com/xxb/herdr-tui/issues/37)) ([8ce778f](https://github.com/xxb/herdr-tui/commit/8ce778fe47ac532b8884e80265f9d638dfc7584e))

## [0.2.0](https://github.com/xxb/herdr-tui/compare/v0.1.0...v0.2.0) (2026-11-13)


### Features

* **build,ci:** add Git build version metadata, Nix version sync, and release-please (Fixes [#33](https://github.com/xxb/herdr-tui/issues/33)) ([#34](https://github.com/xxb/herdr-tui/issues/34)) ([bbde40f](https://github.com/xxb/herdr-tui/commit/bbde40f773f122de5becfd290e184ef4e03ce09b))
* **cli:** prevent accidental nesting in hc, herdr, tmux, zellij, and screen (Fixes [#25](https://github.com/xxb/herdr-tui/issues/25)) ([#26](https://github.com/xxb/herdr-tui/issues/26)) ([ad097c7](https://github.com/xxb/herdr-tui/commit/ad097c7567fd29d15267ec8f3c2b98a2227c8759))
* **hct:** implement multi-tab TUI client for herdr-core ([ac6a091](https://github.com/xxb/herdr-tui/commit/ac6a09154509c1166fe2132369be9bcb4855180f))
* **hct:** implement multi-tab TUI client for herdr-core ([#1](https://github.com/xxb/herdr-tui/issues/1)) ([e2a67b3](https://github.com/xxb/herdr-tui/commit/e2a67b38ba416cd2b1f39f6dbfa677f147709f29))
* **touch:** optimize touch & iPad SSH interactions ([#4](https://github.com/xxb/herdr-tui/issues/4)) ([d9c7c83](https://github.com/xxb/herdr-tui/commit/d9c7c8309e9839fccecbe41d2e7caa9795b7c723))
* **ui:** adopt classic herdr Catppuccin palette for active tab highlight (Fixes [#29](https://github.com/xxb/herdr-tui/issues/29)) ([#30](https://github.com/xxb/herdr-tui/issues/30)) ([6abf832](https://github.com/xxb/herdr-tui/commit/6abf8323fb08d460c0955b8e41167304d5145d79))
* **ui:** dual floating + crosses, top space/tab/+ bar, space popover, and 1-row bottom agent status bar ([#11](https://github.com/xxb/herdr-tui/issues/11)) ([31c4945](https://github.com/xxb/herdr-tui/commit/31c4945e649f31dd6262b204cca707da8b4eec2f))
* **ui:** floating draggable semi-transparent + cross D-pad with centered paste ([#8](https://github.com/xxb/herdr-tui/issues/8)) ([373f9e8](https://github.com/xxb/herdr-tui/commit/373f9e806e8d37f0236af1cc6ee46dcd8e60048d))
* **ui:** fold inactive top-bar tabs via accordion and drop redundant circles (Fixes [#27](https://github.com/xxb/herdr-tui/issues/27)) ([#28](https://github.com/xxb/herdr-tui/issues/28)) ([d5f4220](https://github.com/xxb/herdr-tui/commit/d5f42208f72ddb2ed9894ed5d58e8384a18b7612))
* **ui:** reduce Top Tab Bar height to 2 rows and add far-left Detach button (Fixes [#17](https://github.com/xxb/herdr-tui/issues/17)) ([#18](https://github.com/xxb/herdr-tui/issues/18)) ([7f879ab](https://github.com/xxb/herdr-tui/commit/7f879abb2f9de5c5739f444ce009bdcebd4023f1))
* **ui:** render single-row focused-agent quota bar with used percentage (Fixes [#10](https://github.com/xxb/herdr-tui/issues/10)) ([#12](https://github.com/xxb/herdr-tui/issues/12)) ([c3a3d3e](https://github.com/xxb/herdr-tui/commit/c3a3d3ec3636bbff259be45bceecb2d55b1cb56f))
* **ui:** span dim underline-color across full Top Tab Bar with active tab highlighted ([#24](https://github.com/xxb/herdr-tui/issues/24)) ([070ad60](https://github.com/xxb/herdr-tui/commit/070ad60612ac623e1d7ba881d3aa89a76cc560a5))


### Bug Fixes

* **hct:** address codex review findings (CAS rebase, event channel, resize, drain bound, fuzzy scroll) ([0845282](https://github.com/xxb/herdr-tui/commit/08452825f909b7e3bf92ff15fd95344e011dd0e0))
* **hct:** bind modal actions to target IDs and reject undecodable doc versions ([6b98fd9](https://github.com/xxb/herdr-tui/commit/6b98fd9b972970e3b056f8edd8d8824c2c4f755a))
* **hct:** encode RPC labels as object, handle created/missed events, preserve active space ID ([6f5d4f7](https://github.com/xxb/herdr-tui/commit/6f5d4f7cec0c24367dbe5b62bf4e109dea06a4f5))
* **hct:** preserve fuzzy selection by tab ID, add terminal RAII guard, truncate oversized tab labels ([20778c9](https://github.com/xxb/herdr-tui/commit/20778c9c6931bc77d851c1ee8f0f2abdd96a23ec))
* **hct:** preserve relocated remote tabs on CAS rebase and encode non-alphabetic prefix keys ([33abd09](https://github.com/xxb/herdr-tui/commit/33abd095f69a90b9380a1e22867ee734de3124e9))
* **hct:** refresh foreground cwd and resolve hit/fuzzy targets by stable IDs ([ddb6ac8](https://github.com/xxb/herdr-tui/commit/ddb6ac82e2f201ff1468b0f5ab935abc9c4e0a9b))
* **keys:** preserve combined modifiers when encoding cursor and editing keys ([#1](https://github.com/xxb/herdr-tui/issues/1)) ([d5c4e4b](https://github.com/xxb/herdr-tui/commit/d5c4e4bb6da4c833e353826cdb79903bf38cebc6))
* **model:** confirm terminal death via terminal.list before pruning unseen tabs ([2f8fe83](https://github.com/xxb/herdr-tui/commit/2f8fe8349c816bf1e001d833255dfd3e1010ff90))
* **model:** deduplicate auto-adopted tabs when rebasing create_new_tab/space ([fe4237e](https://github.com/xxb/herdr-tui/commit/fe4237e179026b6f34db13ad45b31cbcb556dc04))
* **perf:** eliminate event-loop RPC stalls, redundant redraws, and rendering allocations ([#16](https://github.com/xxb/herdr-tui/issues/16)) ([1d61216](https://github.com/xxb/herdr-tui/commit/1d612161bbf093be17e06a36bc16c9638b02909a))
* **ui:** make Top Tab Bar compact 1-row and underline emphasized pills ([#22](https://github.com/xxb/herdr-tui/issues/22)) ([5ee393c](https://github.com/xxb/herdr-tui/commit/5ee393c02b5ce2f1250f5daba36c921a22e55eb2))
* **ui:** vertically center 2-row Top Tab Bar labels and move gloss line underneath ([#20](https://github.com/xxb/herdr-tui/issues/20)) ([2cdced6](https://github.com/xxb/herdr-tui/commit/2cdced6e2b9300df820bd4db2777efc6ed9e2272))
* **vt:** translate ECMA-48 HVP (CSI f) and cursor sequences for btop (Fixes [#13](https://github.com/xxb/herdr-tui/issues/13)) ([#14](https://github.com/xxb/herdr-tui/issues/14)) ([0af8ceb](https://github.com/xxb/herdr-tui/commit/0af8ceb2f85e5a25e50d8f49a5e7f1b8c7ebd1c2))


### Performance Improvements

* **terminal:** speed up attach and large multi-line output loading ([#6](https://github.com/xxb/herdr-tui/issues/6)) ([dd1f19f](https://github.com/xxb/herdr-tui/commit/dd1f19f174f363da2168d586279f90adb127f367))
