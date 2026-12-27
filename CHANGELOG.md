# Changelog

All notable changes to Coco Voice are listed here, newest first. From 0.9.5 on,
[release-please](https://github.com/googleapis/release-please) writes each entry
from the conventional commit titles when a release is cut. The user-facing notes
for each version are in [src/content/release-notes/](src/content/release-notes/)
and on the [GitHub Release](https://github.com/coco-research/Coco-Voice/releases).

## [0.29.2](https://github.com/coco-research/Coco-Voice/compare/v0.29.1...v0.29.2) (2026-12-27)


### Fixed

* **bindings:** keep generated TypeScript bindings fresh and fail-soft in debug export ([#521](https://github.com/coco-research/Coco-Voice/issues/521)) ([112c7b4](https://github.com/coco-research/Coco-Voice/commit/112c7b477b3027fc8fef8405f261830315172e81))
* **tray:** fail soft when unbundled tray assets are missing on Linux and Windows ([#520](https://github.com/coco-research/Coco-Voice/issues/520)) ([a2ccf3c](https://github.com/coco-research/Coco-Voice/commit/a2ccf3c2331056fbf2172093c326354cbb11eadf))

## [0.29.1](https://github.com/coco-research/Coco-Voice/compare/v0.29.0...v0.29.1) (2026-12-24)


### Fixed

* **meetings:** keep split-view notes on the main page scroller, unclip focus rings, and restore paused Add audio order ([#512](https://github.com/coco-research/Coco-Voice/issues/512)) ([50fc121](https://github.com/coco-research/Coco-Voice/commit/50fc121c857a9c53b2d8ca443363b176a29246a6))

## [0.29.0](https://github.com/coco-research/Coco-Voice/compare/v0.28.2...v0.29.0) (2026-12-21)


### Added

* **window:** enable maximize, 1200x800 default size, and bounds persistence ([#426](https://github.com/coco-research/Coco-Voice/issues/426)) ([bbed644](https://github.com/coco-research/Coco-Voice/commit/bbed64475bc30fbfb4ed2279390e587d18ab733f))


### Fixed

* log a failed main window maximize ([#518](https://github.com/coco-research/Coco-Voice/issues/518)) ([d8222f3](https://github.com/coco-research/Coco-Voice/commit/d8222f33380718f5aab649c86e08f6943a94d42c))
* **meetings:** clear the transcript timer busy state on error and log retention failures ([#517](https://github.com/coco-research/Coco-Voice/issues/517)) ([85f7def](https://github.com/coco-research/Coco-Voice/commit/85f7deffc50abc6ab1e0a7722a7c5562faead12f))
* **updater:** register install-on-quit command in backend ([#531](https://github.com/coco-research/Coco-Voice/issues/531)) ([1a1b808](https://github.com/coco-research/Coco-Voice/commit/1a1b808c8a82515bd6ff4a283afa296b8ec6e3ff))
* **updater:** wire install-on-quit UI and store flow ([#532](https://github.com/coco-research/Coco-Voice/issues/532)) ([2ac8db2](https://github.com/coco-research/Coco-Voice/commit/2ac8db2d121f084873f45b1f8a036ca422d1c0c8))

## [0.28.2](https://github.com/coco-research/Coco-Voice/compare/v0.28.1...v0.28.2) (2026-12-18)


### Fixed

* **release:** fail closed in resolve_publish_flags and apply_edit ([#525](https://github.com/coco-research/Coco-Voice/issues/525)) ([8e685ab](https://github.com/coco-research/Coco-Voice/commit/8e685abd8e607183b0c24c090fbb4f38d18c7eac))
* **release:** support pre-release channel, skip published on push, add 0.28.1 notes ([#522](https://github.com/coco-research/Coco-Voice/issues/522)) ([6c4c4fa](https://github.com/coco-research/Coco-Voice/commit/6c4c4fa49c48ac552b4aa60c6aadfb5f62a249d8))

## [0.28.1](https://github.com/coco-research/Coco-Voice/compare/v0.28.0...v0.28.1) (2026-12-15)


### Fixed

* **meetings:** bound a stopping meeting's waits for transcription ([#477](https://github.com/coco-research/Coco-Voice/issues/477)) ([87a8724](https://github.com/coco-research/Coco-Voice/commit/87a87243b43ce35e9a11d620cedd7f58ca3d3bda))
* **meetings:** make "Delete transcripts after" delete old transcripts ([#498](https://github.com/coco-research/Coco-Voice/issues/498)) ([d12e27f](https://github.com/coco-research/Coco-Voice/commit/d12e27fbea8f5684ef223e4ce129fa66d69cab0a))
* **updater:** bind default recheck timers to globalThis to prevent Illegal invocation ([#519](https://github.com/coco-research/Coco-Voice/issues/519)) ([f9d0e04](https://github.com/coco-research/Coco-Voice/commit/f9d0e049fe4fff1e3a6e87de57bacc5d7ce9c56a))

## [0.28.0](https://github.com/coco-research/Coco-Voice/compare/v0.27.0...v0.28.0) (2026-12-14)


### Added

* **meetings:** two-column notes and transcript split at &gt;=1080px page container ([#428](https://github.com/coco-research/Coco-Voice/issues/428)) ([7b6aeb5](https://github.com/coco-research/Coco-Voice/commit/7b6aeb5bdff35296c897948cfe610d2883bdb458))


### Fixed

* **meetings:** read the mic stream state under the gate before a probe ([#509](https://github.com/coco-research/Coco-Voice/issues/509)) ([25d97f8](https://github.com/coco-research/Coco-Voice/commit/25d97f8e7ec0124ab0a71c2240bc12d6c991b6fe))
* **meetings:** show error alerts on retry-notes and add-audio failures and unify split layout ([#510](https://github.com/coco-research/Coco-Voice/issues/510)) ([9f4cb0d](https://github.com/coco-research/Coco-Voice/commit/9f4cb0d8fa0a1ff125905e1777688767c58683c1))
* **updater:** check for updates every six hours while the app runs ([#462](https://github.com/coco-research/Coco-Voice/issues/462)) ([76d90ce](https://github.com/coco-research/Coco-Voice/commit/76d90ce9c6c4b7eda628fe58fa17f7f0f48dbc0c))

## [0.27.0](https://github.com/coco-research/Coco-Voice/compare/v0.26.1...v0.27.0) (2026-12-14)


### Added

* **catalog:** add Gemma 4 E4B as a local text model ([#495](https://github.com/coco-research/Coco-Voice/issues/495)) ([ea031c0](https://github.com/coco-research/Coco-Voice/commit/ea031c0a3364a2528d27bc29726e238c652304f0))
* **catalog:** record each model's maker and country ([#489](https://github.com/coco-research/Coco-Voice/issues/489)) ([4f15bbf](https://github.com/coco-research/Coco-Voice/commit/4f15bbfb4562a2e1a29b751cc6854c654ba1c571))
* **cli:** add a headless take eval that times each stage ([#500](https://github.com/coco-research/Coco-Voice/issues/500)) ([8e7dd49](https://github.com/coco-research/Coco-Voice/commit/8e7dd4964237acc5b1cc41b601c7cff01231f8fc))
* **llm:** native prompt formats for Granite 4.2, Ministral 3 and Gemma 4 ([#466](https://github.com/coco-research/Coco-Voice/issues/466)) ([ca2b9fe](https://github.com/coco-research/Coco-Voice/commit/ca2b9fe58e6379bc1a251219ff28fd303640817f))
* **mcp:** let agents list meeting decisions and to-dos without the transcript ([#491](https://github.com/coco-research/Coco-Voice/issues/491)) ([54bc740](https://github.com/coco-research/Coco-Voice/commit/54bc7400c45e4273661b05f61d1a2cfca94bc21f))
* **ui:** replace narrow page wrappers with full-width PageContainer and 70ch prose cap ([#427](https://github.com/coco-research/Coco-Voice/issues/427)) ([2909c49](https://github.com/coco-research/Coco-Voice/commit/2909c493ccb4ac3f96c41fb248da2b707edde92c))


### Fixed

* **cleanup:** paste raw text when dictation clean-up passes 20 seconds ([#478](https://github.com/coco-research/Coco-Voice/issues/478)) ([3927058](https://github.com/coco-research/Coco-Voice/commit/3927058cf949724232c808c80c92ebf1a1badadd))
* **i18n:** build the agent access intro from one key ([#492](https://github.com/coco-research/Coco-Voice/issues/492)) ([a90d14a](https://github.com/coco-research/Coco-Voice/commit/a90d14a6b6e8eb5b640d172177fa5cd02b78271f))
* **llm:** give every provider request a deadline ([#472](https://github.com/coco-research/Coco-Voice/issues/472)) ([fd93a06](https://github.com/coco-research/Coco-Voice/commit/fd93a06dfe87652b68a57dea0f44eb14eebdfdaa))
* **llm:** keep provider error bodies out of model list errors ([#499](https://github.com/coco-research/Coco-Voice/issues/499)) ([69303cf](https://github.com/coco-research/Coco-Voice/commit/69303cf9a85f3960c91a3d88ba5e2d97e3eaf5e7))
* **local-llm:** use the Granite prompt format for hybrid Granite models ([#487](https://github.com/coco-research/Coco-Voice/issues/487)) ([c4bb322](https://github.com/coco-research/Coco-Voice/commit/c4bb322515305c3f01002e6ca18205fd39e87167))
* **mcp:** blank actions audit titles and test two refusal paths ([#503](https://github.com/coco-research/Coco-Voice/issues/503)) ([a861157](https://github.com/coco-research/Coco-Voice/commit/a861157b807577619c6048ee9ec740cb2ffb7efe))
* **meetings:** end a recovered meeting at its last saved segment ([#488](https://github.com/coco-research/Coco-Voice/issues/488)) ([ec6ffeb](https://github.com/coco-research/Coco-Voice/commit/ec6ffeb28835b0b22ce811ec47f0da73a7d52fde))
* **meetings:** end the notes job when it panics or the store will not open ([#474](https://github.com/coco-research/Coco-Voice/issues/474)) ([1bb3e8e](https://github.com/coco-research/Coco-Voice/commit/1bb3e8e407b380934ab43bb8a4c3c1d2c2aac670))
* **meetings:** give every notes model call and job a deadline ([#475](https://github.com/coco-research/Coco-Voice/issues/475)) ([901a81f](https://github.com/coco-research/Coco-Voice/commit/901a81f8748067215b8cdfed6b65cfd6ab6bb0c4))
* **meetings:** log a content-free timing line per live chunk ([#508](https://github.com/coco-research/Coco-Voice/issues/508)) ([7416bd4](https://github.com/coco-research/Coco-Voice/commit/7416bd44994494e6e06284edf8d5755145362294))
* **meetings:** recover the Me mic stream after errors and device changes ([#505](https://github.com/coco-research/Coco-Voice/issues/505)) ([1a2ee91](https://github.com/coco-research/Coco-Voice/commit/1a2ee91732d7f59d71ee37c8e40b1fdf84ead315))
* **meetings:** show a failed transcription with Retry instead of "Nothing was said" ([#485](https://github.com/coco-research/Coco-Voice/issues/485)) ([1b290c9](https://github.com/coco-research/Coco-Voice/commit/1b290c928fbfbdb04f008749b3207482de68b76f))
* **meetings:** undo the optimistic notes retry when the retry fails ([#483](https://github.com/coco-research/Coco-Voice/issues/483)) ([c95d1ae](https://github.com/coco-research/Coco-Voice/commit/c95d1ae93e3d9954575e1f3c42be1cabe39ddf70))
* **notes:** accept grouped citations and keep bracketed prose as text ([#467](https://github.com/coco-research/Coco-Voice/issues/467)) ([9b518ad](https://github.com/coco-research/Coco-Voice/commit/9b518ad896d96ca46b3a76bbd1d12f9b51877a1b))
* **settings:** add a Keychain store for cloud API keys, not yet wired in ([#468](https://github.com/coco-research/Coco-Voice/issues/468)) ([be62e4c](https://github.com/coco-research/Coco-Voice/commit/be62e4c0a44af5a7c1dce58df41695d9698338d1))
* **settings:** handle the timed-out clean-up note in the banner switch ([#481](https://github.com/coco-research/Coco-Voice/issues/481)) ([3dcd820](https://github.com/coco-research/Coco-Voice/commit/3dcd820d95cd25b3ffe969bed87cb6645802e260))
* **settings:** keep cloud API keys in the macOS Keychain ([#469](https://github.com/coco-research/Coco-Voice/issues/469)) ([375c0df](https://github.com/coco-research/Coco-Voice/commit/375c0df5e1a7d3908a6d0e86d3937cdc1bc563c5))
* **settings:** keep Keychain calls outside the settings file lock ([#486](https://github.com/coco-research/Coco-Voice/issues/486)) ([f8fa314](https://github.com/coco-research/Coco-Voice/commit/f8fa314cff802d60d0404ceb5a3914b9733a63fa))
* **settings:** report a failed settings save instead of panicking ([#494](https://github.com/coco-research/Coco-Voice/issues/494)) ([2998329](https://github.com/coco-research/Coco-Voice/commit/29983291ccc75388951f036612c52218716af1e4))
* **settings:** save API keys on a blocking worker and log refused saves ([#484](https://github.com/coco-research/Coco-Voice/issues/484)) ([6147f25](https://github.com/coco-research/Coco-Voice/commit/6147f25934520f38ac751fd6714a3f435df07403))

## [0.26.1](https://github.com/coco-research/Coco-Voice/compare/v0.26.0...v0.26.1) (2026-12-08)


### Fixed

* **mcp:** lead every refusal with how to fix it ([#464](https://github.com/coco-research/Coco-Voice/issues/464)) ([0cd53cb](https://github.com/coco-research/Coco-Voice/commit/0cd53cb6d069582d76682c20a538d4e5dde4ac29))
* **meetings:** always write a fresh backup before a database update ([#459](https://github.com/coco-research/Coco-Voice/issues/459)) ([cf28ddb](https://github.com/coco-research/Coco-Voice/commit/cf28ddb384bcc054ea5080ccc04a50907e704acb)), closes [#455](https://github.com/coco-research/Coco-Voice/issues/455) [#456](https://github.com/coco-research/Coco-Voice/issues/456)
* **meetings:** say how to share only the live meeting on Agent access ([#463](https://github.com/coco-research/Coco-Voice/issues/463)) ([eeb1d4a](https://github.com/coco-research/Coco-Voice/commit/eeb1d4a078df7d06b75515fbfb842df9977fc317))
* **settings:** name Meetings → Agent access in the agents card when Meetings is off ([#461](https://github.com/coco-research/Coco-Voice/issues/461)) ([ef33c4a](https://github.com/coco-research/Coco-Voice/commit/ef33c4acef22d4dbb611070cc7dd74f2665979e0))

## [0.26.0](https://github.com/coco-research/Coco-Voice/compare/v0.25.2...v0.26.0) (2026-12-06)


### Added

* **mcp:** add get_meeting_markdown ([#446](https://github.com/coco-research/Coco-Voice/issues/446)) ([c98eeff](https://github.com/coco-research/Coco-Voice/commit/c98eefff7a60abd383a1d908a9bba515d1338298))
* **mcp:** page list_meetings and add a date range and a change token ([#447](https://github.com/coco-research/Coco-Voice/issues/447)) ([bfdf57a](https://github.com/coco-research/Coco-Voice/commit/bfdf57a1f05d35ba10b254996b7f26c05ace5c62))


### Fixed

* **meetings:** check an existing pre-update backup before reusing it ([#454](https://github.com/coco-research/Coco-Voice/issues/454)) ([7d951fe](https://github.com/coco-research/Coco-Voice/commit/7d951fe502a9377c86e6613d48d0867c5699ad73)), closes [#448](https://github.com/coco-research/Coco-Voice/issues/448)

## [0.25.2](https://github.com/coco-research/Coco-Voice/compare/v0.25.1...v0.25.2) (2026-12-02)


### Fixed

* **mcp:** name the switch and screen in every refusal and add agent_access_status ([#443](https://github.com/coco-research/Coco-Voice/issues/443)) ([0cbd772](https://github.com/coco-research/Coco-Voice/commit/0cbd772695633070cef8e85fb05b08fb853e5d14))

## [0.25.1](https://github.com/coco-research/Coco-Voice/compare/v0.25.0...v0.25.1) (2026-12-02)


### Fixed

* **mcp:** drop unused queued_follow_up from ask_user so replies stay aligned with questions ([#439](https://github.com/coco-research/Coco-Voice/issues/439)) ([714427f](https://github.com/coco-research/Coco-Voice/commit/714427ffbec241726c1347d0b1adabde596ce15c))
* **meetings:** bring back the Agent access page so agents can read meetings ([#441](https://github.com/coco-research/Coco-Voice/issues/441)) ([a91810f](https://github.com/coco-research/Coco-Voice/commit/a91810f403446f4316180549d43ca833d001fc94))

## [0.25.0](https://github.com/coco-research/Coco-Voice/compare/v0.24.0...v0.25.0) (2026-12-02)


### Added

* **mcp:** unify stdio MCP server tool sets, ask_meetings/list_todos dispatch, and audit policy ([#433](https://github.com/coco-research/Coco-Voice/issues/433)) ([e79896c](https://github.com/coco-research/Coco-Voice/commit/e79896c2aaa3b0c43c3c64926d3b4eae86d7ff5f))

## [0.24.0](https://github.com/coco-research/Coco-Voice/compare/v0.23.0...v0.24.0) (2026-12-02)


### Added

* **mcp:** add read_ask_meetings live re-check and sanitized agent-ask bridge revocation ([#432](https://github.com/coco-research/Coco-Voice/issues/432)) ([ebe1e66](https://github.com/coco-research/Coco-Voice/commit/ebe1e66a8a53311ea4b6b8689f97a11afcef17d1))

## [0.23.0](https://github.com/coco-research/Coco-Voice/compare/v0.22.2...v0.23.0) (2026-12-02)


### Added

* **mcp:** fail-closed SQLite probes, audit sanitization, disk override, and read_todos ([#418](https://github.com/coco-research/Coco-Voice/issues/418)) ([c6c8c34](https://github.com/coco-research/Coco-Voice/commit/c6c8c3464cf97e45ab226a61783c848e3ed0690a))

## [0.22.2](https://github.com/coco-research/Coco-Voice/compare/v0.22.1...v0.22.2) (2026-12-01)


### Fixed

* **mcp:** harden private dir/RO sqlite opens, add todos access scope, log bridge startup errors ([#414](https://github.com/coco-research/Coco-Voice/issues/414)) ([d0ce48c](https://github.com/coco-research/Coco-Voice/commit/d0ce48c6142b02dc05b2e12ca3c45491f3bd25f9))

## [0.22.1](https://github.com/coco-research/Coco-Voice/compare/v0.22.0...v0.22.1) (2026-12-01)


### Fixed

* **docs:** keep at most one semver per release-please README line ([#423](https://github.com/coco-research/Coco-Voice/issues/423)) ([60df73f](https://github.com/coco-research/Coco-Voice/commit/60df73fd002690ec9a3631ea99f19b235bcb79bb))

## [0.22.0](https://github.com/coco-research/Coco-Voice/compare/v0.21.0...v0.22.0) (2026-12-01)


### Added

* **models:** add MiniCPM5-2B catalog row, family template, and scoped anti-loop penalty ([#412](https://github.com/coco-research/Coco-Voice/issues/412)) ([1480847](https://github.com/coco-research/Coco-Voice/commit/1480847ec4746ed64aec8968324f3a52f2253610))


### Fixed

* **docs:** update README release versions to 0.21.0 and wire release-please generic updater ([#411](https://github.com/coco-research/Coco-Voice/issues/411)) ([306a3ec](https://github.com/coco-research/Coco-Voice/commit/306a3ec66d7456ed99dfa7ae9e98b3d917743825))

## [0.21.0](https://github.com/coco-research/Coco-Voice/compare/v0.20.14...v0.21.0) (2026-12-01)


### Added

* **models:** add Qwen3-4B-Instruct-2507 as default local model ([#407](https://github.com/coco-research/Coco-Voice/issues/407)) ([b86564c](https://github.com/coco-research/Coco-Voice/commit/b86564c85d6bc20a4b0525739d6cf145f3107a17))

## [0.20.14](https://github.com/coco-research/Coco-Voice/compare/v0.20.13...v0.20.14) (2026-12-01)


### Fixed

* **build:** emit worktree-safe git and env rerun directives for COCO_GIT_SHA ([#406](https://github.com/coco-research/Coco-Voice/issues/406)) ([1474fff](https://github.com/coco-research/Coco-Voice/commit/1474fff7235470367c1fcbede56e967dc46b457e))

## [0.20.13](https://github.com/coco-research/Coco-Voice/compare/v0.20.12...v0.20.13) (2026-12-01)


### Fixed

* **meetings:** suppress speaker bleed on Me track, align track clocks, and sort live transcript ([#404](https://github.com/coco-research/Coco-Voice/issues/404)) ([72754f8](https://github.com/coco-research/Coco-Voice/commit/72754f8a285bb176f09c9add2addd32f06ad79c3))

## [0.20.12](https://github.com/coco-research/Coco-Voice/compare/v0.20.11...v0.20.12) (2026-12-01)


### Fixed

* **meetings:** add 450 ms VAD pre-roll, loud-to-soft reset/gain, 25-30 s overlap split, and pause flush ([#400](https://github.com/coco-research/Coco-Voice/issues/400)) ([0dcb0ad](https://github.com/coco-research/Coco-Voice/commit/0dcb0ad80c33a285a162c2d51416dc7a19143a5e))

## [0.20.11](https://github.com/coco-research/Coco-Voice/compare/v0.20.10...v0.20.11) (2026-12-01)


### Fixed

* enable multi-piece map-merge meeting notes past the 4,096 context limit ([#397](https://github.com/coco-research/Coco-Voice/issues/397)) ([149b200](https://github.com/coco-research/Coco-Voice/commit/149b200837a45ec7582d81ce927032fdf469cd61))

## [0.20.10](https://github.com/coco-research/Coco-Voice/compare/v0.20.9...v0.20.10) (2026-11-30)


### Fixed

* carry cleaned meeting window titles, use local-time fallback, and show under-1-min duration ([#395](https://github.com/coco-research/Coco-Voice/issues/395)) ([c0c4709](https://github.com/coco-research/Coco-Voice/commit/c0c470988c0c99cce303f6574667c2311f1e5e47))
* enable Qwen3-4B download on Models and show retry on failure ([#394](https://github.com/coco-research/Coco-Voice/issues/394)) ([7401420](https://github.com/coco-research/Coco-Voice/commit/7401420241b9d9d19be8c6e819d53c325d1ece8b))
* keep notice descriptions readable in Light appearance ([#392](https://github.com/coco-research/Coco-Voice/issues/392)) ([db07c4a](https://github.com/coco-research/Coco-Voice/commit/db07c4a91d893fc600a0096545fad3d0ce408a1f))
* keep the Try again button in the shortcut notice on one line ([#389](https://github.com/coco-research/Coco-Voice/issues/389)) ([06a2fc9](https://github.com/coco-research/Coco-Voice/commit/06a2fc9e916ec3c79ce23d58970ab25a7e99fd18))
* match active calendar event at start, fix Coming up race, and add work-calendar opt-in ([#396](https://github.com/coco-research/Coco-Voice/issues/396)) ([f20f11d](https://github.com/coco-research/Coco-Voice/commit/f20f11dc00c2c59d44a6674bdecd99fffe4a4515))

## [0.20.9](https://github.com/coco-research/Coco-Voice/compare/v0.20.8...v0.20.9) (2026-11-26)


### Fixed

* delete only the removed model's file from the Hugging Face cache ([#373](https://github.com/coco-research/Coco-Voice/issues/373)) ([069bfef](https://github.com/coco-research/Coco-Voice/commit/069bfefadabb2bb06b7e0ec28b51f32ebfe5dc1f))

## [0.20.8](https://github.com/coco-research/Coco-Voice/compare/v0.20.7...v0.20.8) (2026-11-26)


### Fixed

* enforce prompt token budget when merging multi-piece meeting ask answers ([#374](https://github.com/coco-research/Coco-Voice/issues/374)) ([df1aca0](https://github.com/coco-research/Coco-Voice/commit/df1aca00720b06b15d0cd9da8f47cd9ef3356f98))

## [0.20.7](https://github.com/coco-research/Coco-Voice/compare/v0.20.6...v0.20.7) (2026-11-26)


### Fixed

* serialize meeting pause with capture writes and enforce lock order ([#380](https://github.com/coco-research/Coco-Voice/issues/380)) ([cd0eec9](https://github.com/coco-research/Coco-Voice/commit/cd0eec9b591fbdfa508b2e78aa32f5a14356081e))

## [0.20.6](https://github.com/coco-research/Coco-Voice/compare/v0.20.5...v0.20.6) (2026-11-26)


### Fixed

* push recent-scope segment limit into SQL query ([#375](https://github.com/coco-research/Coco-Voice/issues/375)) ([9f4dc90](https://github.com/coco-research/Coco-Voice/commit/9f4dc90e66a1536239a184b78ac32f8f0bfaf66f))

## [0.20.5](https://github.com/coco-research/Coco-Voice/compare/v0.20.4...v0.20.5) (2026-11-26)


### Fixed

* credit the CC-BY-4.0 speech models in Acknowledgments and README ([#371](https://github.com/coco-research/Coco-Voice/issues/371)) ([c14577e](https://github.com/coco-research/Coco-Voice/commit/c14577ed12c3ab2cfddc43502d22e635626c05a8))

## [0.20.4](https://github.com/coco-research/Coco-Voice/compare/v0.20.3...v0.20.4) (2026-11-26)


### Fixed

* **ci:** retry release uploads and clear leftover partial assets ([#364](https://github.com/coco-research/Coco-Voice/issues/364)) ([1e1b941](https://github.com/coco-research/Coco-Voice/commit/1e1b9417504ddc78f20e07de607aa69861509fb9))

## [0.20.3](https://github.com/coco-research/Coco-Voice/compare/v0.20.2...v0.20.3) (2026-11-25)


### Fixed

* write meeting notes for longer meetings and follow custom template headings ([#355](https://github.com/coco-research/Coco-Voice/issues/355)) ([e9b9794](https://github.com/coco-research/Coco-Voice/commit/e9b979456acb6213acf577380e7a81ad773eb0e7))

## [0.20.2](https://github.com/coco-research/Coco-Voice/compare/v0.11.0...v0.20.2) (2026-11-25)


### Added

* choose one-shot or pieces for meeting notes ([#244](https://github.com/coco-research/Coco-Voice/issues/244)) ([8bdcede](https://github.com/coco-research/Coco-Voice/commit/8bdcede7c47421cb523b4d9821b9551f7ae87f77))
* **dictation:** add opt-in local stdio ask_user pill bridge ([#275](https://github.com/coco-research/Coco-Voice/issues/275)) ([244c447](https://github.com/coco-research/Coco-Voice/commit/244c4475cb45d9d9404aec5cdef96bbc21fc0beb))
* **meetings:** add local SQLite BM25 index, cited meeting Q&A, and spoken WAV queries ([#269](https://github.com/coco-research/Coco-Voice/issues/269)) ([2ea16ab](https://github.com/coco-research/Coco-Voice/commit/2ea16ab571b278c860785feefa602946dbe8327b))
* **meetings:** delete a meeting with its notes and audio ([#252](https://github.com/coco-research/Coco-Voice/issues/252)) ([eae0234](https://github.com/coco-research/Coco-Voice/commit/eae0234f2b9f3999339215b48faceea067f007e5))
* **meetings:** enable meetings in macOS release builds only ([#264](https://github.com/coco-research/Coco-Voice/issues/264)) ([dbd5778](https://github.com/coco-research/Coco-Voice/commit/dbd577891822c3d922fc879effa90aeb9efa6f9c))
* **meetings:** extract and sync cross-meeting spoken to-dos ([#274](https://github.com/coco-research/Coco-Voice/issues/274)) ([cda3eb4](https://github.com/coco-research/Coco-Voice/commit/cda3eb4e7634fa95e013988ae8e46c3aed969168))
* **meetings:** list meetings and search them by any text ([#250](https://github.com/coco-research/Coco-Voice/issues/250)) ([64491f6](https://github.com/coco-research/Coco-Voice/commit/64491f63e924f6bec4bab135f5f4aeb16858a0ac))
* merge meeting note lines across transcript pieces ([#242](https://github.com/coco-research/Coco-Voice/issues/242)) ([a4e7534](https://github.com/coco-research/Coco-Voice/commit/a4e7534a32c3950a3141221a19f06609486a09be))
* **settings:** add What goes online network disclosure section to About ([#265](https://github.com/coco-research/Coco-Voice/issues/265)) ([dbd9355](https://github.com/coco-research/Coco-Voice/commit/dbd9355c4f92d2899dc9b4c64b7d7f073fb1e850))
* **shell:** add grouped Home, Meetings, and Voice navigation shell ([#288](https://github.com/coco-research/Coco-Voice/issues/288)) ([e5dabd2](https://github.com/coco-research/Coco-Voice/commit/e5dabd23d0d37883f032586b16097b390a58312e))


### Fixed

* **ci:** create the folders ort-sys copies DLLs into on Windows ([#259](https://github.com/coco-research/Coco-Voice/issues/259)) ([413c1da](https://github.com/coco-research/Coco-Voice/commit/413c1da0f90f3e432a0bf8598413085964289a82))
* **ci:** fetch Windows ONNX Runtime from NuGet, pinned by SHA-256 ([#263](https://github.com/coco-research/Coco-Voice/issues/263)) ([874054d](https://github.com/coco-research/Coco-Voice/commit/874054d186a8e141e14f7c5fff5b5f38f1c2df19))
* keep a live meeting recording when the meeting store reopens ([#346](https://github.com/coco-research/Coco-Voice/issues/346)) ([0535b4f](https://github.com/coco-research/Coco-Voice/commit/0535b4faea2b862232997d91cd423396fbe5e4a0))
* keep meeting Stop and Pause off the main thread and pause recording ([#351](https://github.com/coco-research/Coco-Voice/issues/351)) ([126f4e7](https://github.com/coco-research/Coco-Voice/commit/126f4e73a72ff5faec4f4d7e9753539cedb6db7d))
* let a new meeting start after the last one finishes ([#342](https://github.com/coco-research/Coco-Voice/issues/342)) ([623509b](https://github.com/coco-research/Coco-Voice/commit/623509b98bae87c9acfc6ed4cf710b33b86ee509))
* let Ask answer questions asked in different words ([#348](https://github.com/coco-research/Coco-Voice/issues/348)) ([5536d5f](https://github.com/coco-research/Coco-Voice/commit/5536d5fceeaba9fe3638701a8435161a72af47fe))
* make the clean-up card download the clean-up model ([#344](https://github.com/coco-research/Coco-Voice/issues/344)) ([632b81a](https://github.com/coco-research/Coco-Voice/commit/632b81aa5b85c288ecdce96507fa9af6cf2d00af))
* **meetings:** drop the second MeetingSegment definition ([#262](https://github.com/coco-research/Coco-Voice/issues/262)) ([413c5f1](https://github.com/coco-research/Coco-Voice/commit/413c5f17dfc03c6ddf6a16ef30fd4c9e83918e87))
* **meetings:** keep a meeting chunk waiting out a dictation stream ([#238](https://github.com/coco-research/Coco-Voice/issues/238)) ([4fa7726](https://github.com/coco-research/Coco-Voice/commit/4fa7726717ecdc1b165bc1c9132ee23315d2f68e))
* **meetings:** keep the tap IO thread off the pool after a stop ([#236](https://github.com/coco-research/Coco-Voice/issues/236)) ([696ac48](https://github.com/coco-research/Coco-Voice/commit/696ac48553ba23adaeb8a301c2ad0a1ca05520fc))
* **meetings:** let the meeting planner pin the installed ONNX Parakeet ([#225](https://github.com/coco-research/Coco-Voice/issues/225)) ([f717536](https://github.com/coco-research/Coco-Voice/commit/f7175361474441191899ad2817dad1013cbf5c60))
* **meetings:** make history re-transcribe take the meeting lock ([#239](https://github.com/coco-research/Coco-Voice/issues/239)) ([da42606](https://github.com/coco-research/Coco-Voice/commit/da42606d1fb237d14aba03ff8bd1acd36e9c858b))
* **models:** surface typed model download failure cause and Try again ([#306](https://github.com/coco-research/Coco-Voice/issues/306)) ([6efab75](https://github.com/coco-research/Coco-Voice/commit/6efab75ac4b888cb50bc815997a778842f4e73f7))
* open the cited meeting when you click a source in Ask ([#331](https://github.com/coco-research/Coco-Voice/issues/331)) ([9129cb7](https://github.com/coco-research/Coco-Voice/commit/9129cb7036d76dc49ecd4d7ac853707b8f1aea66))
* report failed meeting deletes and never show sample lines as a transcript ([#327](https://github.com/coco-research/Coco-Voice/issues/327)) ([4ee81b4](https://github.com/coco-research/Coco-Voice/commit/4ee81b4257f5d033a28e3d78a9926d55e89ee2ad))
* say "Still working" on a busy press and lock the model picker while recording ([#253](https://github.com/coco-research/Coco-Voice/issues/253)) ([409caa5](https://github.com/coco-research/Coco-Voice/commit/409caa5732a5d4e7f82e040d4bf75f0fbc0b1742)), closes [#218](https://github.com/coco-research/Coco-Voice/issues/218)
* say Google Meet is in a call only when the tab shows a meeting code ([#326](https://github.com/coco-research/Coco-Voice/issues/326)) ([43f1153](https://github.com/coco-research/Coco-Voice/commit/43f1153f2cf6be13b3b41b31e689794cdf1c69be))
* settings labels, the coming-up meeting status, and the frontend suite in CI ([#328](https://github.com/coco-research/Coco-Voice/issues/328)) ([8ba12cd](https://github.com/coco-research/Coco-Voice/commit/8ba12cdce6e62791c28eb268b585e4f5a0e28a61))
* show the first try-it take once in onboarding ([#338](https://github.com/coco-research/Coco-Voice/issues/338)) ([8b37487](https://github.com/coco-research/Coco-Voice/commit/8b374873a7c8c015d1ff05626c8098f1584308ed))
* spot a stale Accessibility entry on the permission screen ([#303](https://github.com/coco-research/Coco-Voice/issues/303)) ([97a73b3](https://github.com/coco-research/Coco-Voice/commit/97a73b34013aec1c7ee02fe08de6a1ef09f5dd40))
* treat a permission check that can't complete as not granted ([#248](https://github.com/coco-research/Coco-Voice/issues/248)) ([3082746](https://github.com/coco-research/Coco-Voice/commit/3082746a1253fa30bddc57dce8d4e669576c7f80)), closes [#217](https://github.com/coco-research/Coco-Voice/issues/217)
* use the chosen note template when writing meeting notes ([#333](https://github.com/coco-research/Coco-Voice/issues/333)) ([47389f5](https://github.com/coco-research/Coco-Voice/commit/47389f561be9e1bf5be5621ce4462dc5e53f11a7))


### Miscellaneous

* bring the 0.20 line to main ([fd9ea8f](https://github.com/coco-research/Coco-Voice/commit/fd9ea8f111661e6586e5a6f015034513045d6a42))

## [0.11.0](https://github.com/coco-research/Coco-Voice/compare/v0.10.1...v0.11.0) (2026-11-17)


### Added

* meeting notes core with segment citations ([#241](https://github.com/coco-research/Coco-Voice/issues/241)) ([f0ad288](https://github.com/coco-research/Coco-Voice/commit/f0ad288e60ee0836f14ae45501f263da3db653ca))
* score WER with number words and digits treated as equal ([#221](https://github.com/coco-research/Coco-Voice/issues/221)) ([9214389](https://github.com/coco-research/Coco-Voice/commit/921438940762a600971124ebd0e56111bf1633de))
* store meeting notes and notepad points ([#243](https://github.com/coco-research/Coco-Voice/issues/243)) ([006a766](https://github.com/coco-research/Coco-Voice/commit/006a76629f3340811e489dcaca428088646e82af))


### Fixed

* hold transcription toggles until startup has managed the managers ([#245](https://github.com/coco-research/Coco-Voice/issues/245)) ([a748aa6](https://github.com/coco-research/Coco-Voice/commit/a748aa6203905069810ee3f679884fd105daa448)), closes [#212](https://github.com/coco-research/Coco-Voice/issues/212)
* **llm:** build against llama-cpp-2 0.1.161 ([#249](https://github.com/coco-research/Coco-Voice/issues/249)) ([77052f5](https://github.com/coco-research/Coco-Voice/commit/77052f580c4d07349e6cf025e608fe7df354db17)), closes [#233](https://github.com/coco-research/Coco-Voice/issues/233)
* **meetings:** drop a misaligned tap buffer instead of reading it ([#234](https://github.com/coco-research/Coco-Voice/issues/234)) ([53e71be](https://github.com/coco-research/Coco-Voice/commit/53e71be21e64f058d316c10b6cb1738dc95b4efc))
* **meetings:** parse Info.plist for the system-audio usage string ([#235](https://github.com/coco-research/Coco-Voice/issues/235)) ([09d415a](https://github.com/coco-research/Coco-Voice/commit/09d415a7f4db9524e555d6b0f17d4c234aa4f77f))
* use the backend key recorder for coco_voice_keys ([#246](https://github.com/coco-research/Coco-Voice/issues/246)) ([4f55528](https://github.com/coco-research/Coco-Voice/commit/4f5552899dc9884606cfeef4995060ec820dd0b7)), closes [#219](https://github.com/coco-research/Coco-Voice/issues/219)

## [0.10.1](https://github.com/coco-research/Coco-Voice/compare/v0.10.0...v0.10.1) (2026-11-16)


### Fixed

* apply the legal hold to every model source, not only Hugging Face ([#173](https://github.com/coco-research/Coco-Voice/issues/173)) ([5ce6a28](https://github.com/coco-research/Coco-Voice/commit/5ce6a284f397aac084dd87c6c8b78c3befce387a))
* cancelling a model download stops only that download ([#135](https://github.com/coco-research/Coco-Voice/issues/135)) ([b306eb3](https://github.com/coco-research/Coco-Voice/commit/b306eb344cbed41e1949494316c992a618b88c6c))
* check every catalog model's download against its SHA-256 ([#180](https://github.com/coco-research/Coco-Voice/issues/180)) ([9a7e453](https://github.com/coco-research/Coco-Voice/commit/9a7e4535896f4e9c8bb70c70acf821b040c9ba0f))
* format scripts/wer.ts so main's code-quality check passes again ([#183](https://github.com/coco-research/Coco-Voice/issues/183)) ([113e3bc](https://github.com/coco-research/Coco-Voice/commit/113e3bc2439a6fd482abef512b442670ef0974c1))
* keep models people already downloaded when the catalog pins, hashes or moves them ([#193](https://github.com/coco-research/Coco-Voice/issues/193)) ([89b8bae](https://github.com/coco-research/Coco-Voice/commit/89b8baecdb8482f2809abbd166c7109ff0205415))
* label Whisper large-v3-turbo MIT and pin licences to the converted source ([#181](https://github.com/coco-research/Coco-Voice/issues/181)) ([0ea3e4c](https://github.com/coco-research/Coco-Voice/commit/0ea3e4cd3ffcf0a052996adb0994ca9fcf53511b))
* pin every catalog model to a commit instead of main ([#179](https://github.com/coco-research/Coco-Voice/issues/179)) ([d0a279f](https://github.com/coco-research/Coco-Voice/commit/d0a279f9e9d8e9f041b6787836a800f67c405355))
* reuse a model already in the shared cache instead of downloading it again ([#136](https://github.com/coco-research/Coco-Voice/issues/136)) ([df4b703](https://github.com/coco-research/Coco-Voice/commit/df4b70334ce9f347940c01d95d66fc1ccb220e9b))
* say how to re-add Coco Voice in Accessibility after the update ([4fff70e](https://github.com/coco-research/Coco-Voice/commit/4fff70e10cbf6432d4614d16cec8356ab00f64a7))
* say why a shortcut can't be registered, and offer Try again ([#149](https://github.com/coco-research/Coco-Voice/issues/149)) ([7512e17](https://github.com/coco-research/Coco-Voice/commit/7512e179ca73b50b8e4f8452a263ea8e4bdae3e9))
* ship the system-audio permission text only in meetings builds ([#254](https://github.com/coco-research/Coco-Voice/issues/254)) ([2b60771](https://github.com/coco-research/Coco-Voice/commit/2b60771f6af16a4e95f58a6ca587dd9a3dd02a1d))

## [0.10.0](https://github.com/coco-research/Coco-Voice/compare/v0.9.6...v0.10.0) (2026-10-28)


### Added

* add an on-device cleanup eval (30 takes, one command) ([#101](https://github.com/coco-research/Coco-Voice/issues/101)) ([36d202a](https://github.com/coco-research/Coco-Voice/commit/36d202ab5d5985ad4069defbbcc85d5df5305533))
* add the on-device llama.cpp cleanup module (macOS, not wired yet) ([#89](https://github.com/coco-research/Coco-Voice/issues/89)) ([00c234e](https://github.com/coco-research/Coco-Voice/commit/00c234e9b48813cebc6c4c7892458306d07196dd))
* drop spoken self-corrections in the default cleanup prompts ([#90](https://github.com/coco-research/Coco-Voice/issues/90)) ([634dde2](https://github.com/coco-research/Coco-Voice/commit/634dde244e003dfc849d9c1c1a7a0afb43259ce1))
* keep dictated text on the clipboard by default on macOS ([#140](https://github.com/coco-research/Coco-Voice/issues/140)) ([7e4bc59](https://github.com/coco-research/Coco-Voice/commit/7e4bc5941a4db65a1bc220bed8499bc996987547))
* list Qwen3-4B for on-device cleanup and add its settings row ([#103](https://github.com/coco-research/Coco-Voice/issues/103)) ([a1b95d0](https://github.com/coco-research/Coco-Voice/commit/a1b95d04daacb07189650c11282cdcbfc4cded54))
* run cleanup on the on-device model and resolve the provider ([#104](https://github.com/coco-research/Coco-Voice/issues/104)) ([043bc7d](https://github.com/coco-research/Coco-Voice/commit/043bc7d9c6972a226d4fc41487071d31b3763121))
* show a "not cleaned" row in the overlay when cleanup did not run ([#112](https://github.com/coco-research/Coco-Voice/issues/112)) ([449d9c6](https://github.com/coco-research/Coco-Voice/commit/449d9c6e1883996ddc8a0e0522b0de30cf1464d7))
* show each downloadable model's licence, linked to its publisher ([#132](https://github.com/coco-research/Coco-Voice/issues/132)) ([80f5195](https://github.com/coco-research/Coco-Voice/commit/80f51958dc89a26e94b3186ab65cb5c924cf4408))
* show on-device cleanup progress in the overlay ([#131](https://github.com/coco-research/Coco-Voice/issues/131)) ([4336a06](https://github.com/coco-research/Coco-Voice/commit/4336a06405d98417b1d19eba42cfdbffe26d2f0a))
* show one settings banner with one fix when cleanup can't run ([#119](https://github.com/coco-research/Coco-Voice/issues/119)) ([884358c](https://github.com/coco-research/Coco-Voice/commit/884358c0079527ee6aea40c6bda7eb2d5447d08b))
* tell the UI why cleanup did not run, and hold the overlay ([#107](https://github.com/coco-research/Coco-Voice/issues/107)) ([35f63b5](https://github.com/coco-research/Coco-Voice/commit/35f63b509b14bed3a18584a4579803c74ec64b80))
* use the measured on-device prompt for unedited stock prompts ([#122](https://github.com/coco-research/Coco-Voice/issues/122)) ([3ed7837](https://github.com/coco-research/Coco-Voice/commit/3ed783707e858a4e368f6670d0843587a7b412ea))


### Fixed

* bind verified models to the exact file that was hashed ([#100](https://github.com/coco-research/Coco-Voice/issues/100)) ([a6dbeb1](https://github.com/coco-research/Coco-Voice/commit/a6dbeb1fd4756f59c6b96384907b8643bce1b9e1))
* **catalog:** pause two Fun-ASR models pending licence review ([#133](https://github.com/coco-research/Coco-Voice/issues/133)) ([123989b](https://github.com/coco-research/Coco-Voice/commit/123989b0c6a57c2ac8ce01e4b05bc81edabf91f0))
* **ci:** keep a separate Rust cache per runner image ([#106](https://github.com/coco-research/Coco-Voice/issues/106)) ([b0b2e5d](https://github.com/coco-research/Coco-Voice/commit/b0b2e5d4d6c012fb0fcd4e6c1f607a3d8d2225c6))
* **ci:** skip llama.cpp's OpenSSL lookup so macOS builds work again ([#105](https://github.com/coco-research/Coco-Voice/issues/105)) ([8a42400](https://github.com/coco-research/Coco-Voice/commit/8a42400e048523de94506db52df9a22144250593))
* drop held and non-commercial models from the catalog ([#110](https://github.com/coco-research/Coco-Voice/issues/110)) ([50f632e](https://github.com/coco-research/Coco-Voice/commit/50f632ee3dc08f499e1d7c81fce1227d5b3984a4))
* drop the unused store permission from the webviews ([#127](https://github.com/coco-research/Coco-Voice/issues/127)) ([5d4dd95](https://github.com/coco-research/Coco-Voice/commit/5d4dd954a43fb19ab9bebb6f977c523831961f98))
* keep the app's data and log folders private to the user ([#129](https://github.com/coco-research/Coco-Voice/issues/129)) ([bb3f894](https://github.com/coco-research/Coco-Voice/commit/bb3f8943a2785512cee8b2be461da41c0016fd65))
* keep the transcript on the clipboard when a paste fails ([#134](https://github.com/coco-research/Coco-Voice/issues/134)) ([4fee6f7](https://github.com/coco-research/Coco-Voice/commit/4fee6f79df86ddd088da16bfaf78759b4c562201))
* mention Universal Clipboard in the clipboard privacy hint ([#158](https://github.com/coco-research/Coco-Voice/issues/158)) ([36e455e](https://github.com/coco-research/Coco-Voice/commit/36e455e3ca413d39ce14dc6eb2e84ef3235424e7))
* never write dictated text to the log file ([#108](https://github.com/coco-research/Coco-Voice/issues/108)) ([61be943](https://github.com/coco-research/Coco-Voice/commit/61be9438e1d604f7cafd2144e462f6fd0d9ccf78))
* paste without freezing the Coco Voice window ([#102](https://github.com/coco-research/Coco-Voice/issues/102)) ([13d3df9](https://github.com/coco-research/Coco-Voice/commit/13d3df987bdb2552d3cbff3c8ba53e5491d085e4))
* remove the donate button ([#138](https://github.com/coco-research/Coco-Voice/issues/138)) ([fbc061f](https://github.com/coco-research/Coco-Voice/commit/fbc061f001339b204f5428ec2a2190d4c34361a2))
* save every settings change under the settings lock ([#93](https://github.com/coco-research/Coco-Voice/issues/93)) ([398a154](https://github.com/coco-research/Coco-Voice/commit/398a154a77c872b31074be09659838476362641e))
* skip the paste when macOS secure input is on ([#137](https://github.com/coco-research/Coco-Voice/issues/137)) ([5f99645](https://github.com/coco-research/Coco-Voice/commit/5f9964580d7f0845b7e9aa763164a1cbdade1950))
* verify the SHA-256 of Hugging Face model downloads ([#92](https://github.com/coco-research/Coco-Voice/issues/92)) ([a6606d2](https://github.com/coco-research/Coco-Voice/commit/a6606d292546172fe8dea0c746491eb2a55c6a86))

## [0.9.6](https://github.com/coco-research/Coco-Voice/compare/v0.9.5...v0.9.6) (2026-10-08)


### Fixed

* add a release finalize script that works on drafts and checks the draft first ([#80](https://github.com/coco-research/Coco-Voice/issues/80)) ([c29c075](https://github.com/coco-research/Coco-Voice/commit/c29c0752647458b344400329ec068249b0122408))

## [0.9.5](https://github.com/coco-research/Coco-Voice/compare/v0.9.4...v0.9.5) (2026-10-07)


### Fixed

* build PR code without repository secrets or a write token ([2c3cdd3](https://github.com/coco-research/Coco-Voice/commit/2c3cdd3834ea98c99a451b578d7ed468c3da557b))
* build PR code without repository secrets or a write token ([b5459a1](https://github.com/coco-research/Coco-Voice/commit/b5459a11d4171c8afb1c174d7725fe5095588300))
* build PR code without repository secrets or a write token ([#22](https://github.com/coco-research/Coco-Voice/issues/22)) ([b5459a1](https://github.com/coco-research/Coco-Voice/commit/b5459a11d4171c8afb1c174d7725fe5095588300))
* **ci:** keep PR test builds out of the Rust cache ([b60cc6e](https://github.com/coco-research/Coco-Voice/commit/b60cc6e77c746c4c6d934d8b90f9fe7ae1dfb1d3))
* **ci:** keep PR test builds out of the Rust cache ([#56](https://github.com/coco-research/Coco-Voice/issues/56)) ([b60cc6e](https://github.com/coco-research/Coco-Voice/commit/b60cc6e77c746c4c6d934d8b90f9fe7ae1dfb1d3))
* clear model loading if the load thread panics ([#29](https://github.com/coco-research/Coco-Voice/issues/29)) ([475c32e](https://github.com/coco-research/Coco-Voice/commit/475c32e40a93e6b5cedb0809233c473c091e9abe)), closes [#10](https://github.com/coco-research/Coco-Voice/issues/10)
* delete graphemes, including the trailing space, when a correction replaces text ([#34](https://github.com/coco-research/Coco-Voice/issues/34)) ([88f8c04](https://github.com/coco-research/Coco-Voice/commit/88f8c0412e38dd1dd51c787c4adeb4560488d7ba)), closes [#16](https://github.com/coco-research/Coco-Voice/issues/16)
* do not panic when the settings store fails ([2cf64fd](https://github.com/coco-research/Coco-Voice/commit/2cf64fddf108738a9f9fd962ed9a917b555a7040)), closes [#18](https://github.com/coco-research/Coco-Voice/issues/18)
* do not wipe a non-text clipboard when pasting ([28c4187](https://github.com/coco-research/Coco-Voice/commit/28c418738d6f46b1c8bdf4ad3b65a0bf3cb2b18d)), closes [#9](https://github.com/coco-research/Coco-Voice/issues/9)
* do not wipe a non-text clipboard when pasting ([#32](https://github.com/coco-research/Coco-Voice/issues/32)) ([28c4187](https://github.com/coco-research/Coco-Voice/commit/28c418738d6f46b1c8bdf4ad3b65a0bf3cb2b18d))
* fall back to batch only after a timed-out stream returns the engine ([#31](https://github.com/coco-research/Coco-Voice/issues/31)) ([a96f30f](https://github.com/coco-research/Coco-Voice/commit/a96f30fbc12f6086ef7e427d134ea75444b39a5a)), closes [#11](https://github.com/coco-research/Coco-Voice/issues/11)
* keep apostrophes and quotes in corrections ([c350285](https://github.com/coco-research/Coco-Voice/commit/c350285078d3971b6cf4b0c8ed74d3f4852f44fc))
* keep apostrophes and quotes in corrections ([#55](https://github.com/coco-research/Coco-Voice/issues/55)) ([c350285](https://github.com/coco-research/Coco-Voice/commit/c350285078d3971b6cf4b0c8ed74d3f4852f44fc))
* let build.yml inherit permissions from its caller ([2c3cdd3](https://github.com/coco-research/Coco-Voice/commit/2c3cdd3834ea98c99a451b578d7ed468c3da557b))
* let build.yml inherit permissions from its caller ([b5459a1](https://github.com/coco-research/Coco-Voice/commit/b5459a11d4171c8afb1c174d7725fe5095588300))
* make main CI green (translations, lint, format, nix) ([#20](https://github.com/coco-research/Coco-Voice/issues/20)) ([f7f4c9b](https://github.com/coco-research/Coco-Voice/commit/f7f4c9ba1d2f59f09645c48e398d6e11ed1f9ede))
* make mute-while-recording ordered, tracked and restored ([#24](https://github.com/coco-research/Coco-Voice/issues/24)) ([f6cc024](https://github.com/coco-research/Coco-Voice/commit/f6cc0248c5ec76a63e570c59414277b0119c4a4e)), closes [#4](https://github.com/coco-research/Coco-Voice/issues/4) [#5](https://github.com/coco-research/Coco-Voice/issues/5) [#6](https://github.com/coco-research/Coco-Voice/issues/6)
* make unsigned builds pass on macOS and the Linux package check ([2c3cdd3](https://github.com/coco-research/Coco-Voice/commit/2c3cdd3834ea98c99a451b578d7ed468c3da557b))
* make unsigned builds pass on macOS and the Linux package check ([b5459a1](https://github.com/coco-research/Coco-Voice/commit/b5459a11d4171c8afb1c174d7725fe5095588300))
* match the npm dialog and updater plugins to their Rust crates ([#72](https://github.com/coco-research/Coco-Voice/issues/72)) ([864bca7](https://github.com/coco-research/Coco-Voice/commit/864bca7ea1d74a700ca8b69e93fd3e7da576968f))
* move existing installs from the old 60 ms restore delay to 300 ms ([212a631](https://github.com/coco-research/Coco-Voice/commit/212a6318ae4c1f442dae9b19bcae045ec86006c8))
* never paste an empty cleanup result ([#66](https://github.com/coco-research/Coco-Voice/issues/66)) ([cc459ed](https://github.com/coco-research/Coco-Voice/commit/cc459ed8337056683c54dd2ba51468b9fcd4c404))
* never save defaults over settings after a failed read ([2cf64fd](https://github.com/coco-research/Coco-Voice/commit/2cf64fddf108738a9f9fd962ed9a917b555a7040))
* never save defaults over settings after a failed read ([#27](https://github.com/coco-research/Coco-Voice/issues/27)) ([2cf64fd](https://github.com/coco-research/Coco-Voice/commit/2cf64fddf108738a9f9fd962ed9a917b555a7040))
* point the Windows package check at coco-voice.exe ([2c3cdd3](https://github.com/coco-research/Coco-Voice/commit/2c3cdd3834ea98c99a451b578d7ed468c3da557b))
* point the Windows package check at coco-voice.exe ([b5459a1](https://github.com/coco-research/Coco-Voice/commit/b5459a11d4171c8afb1c174d7725fe5095588300))
* put the old hotkey back if rebinding fails ([#25](https://github.com/coco-research/Coco-Voice/issues/25)) ([2582832](https://github.com/coco-research/Coco-Voice/commit/25828327034973c0bc1072574b286f1025e591af)), closes [#7](https://github.com/coco-research/Coco-Voice/issues/7)
* refuse a microphone change while a take is in progress ([1203be9](https://github.com/coco-research/Coco-Voice/commit/1203be912db462734801a183da92a4120f904276))
* refuse a microphone change while a take is in progress ([#35](https://github.com/coco-research/Coco-Voice/issues/35)) ([1203be9](https://github.com/coco-research/Coco-Voice/commit/1203be912db462734801a183da92a4120f904276))
* register and unregister the cancel shortcut in order ([#26](https://github.com/coco-research/Coco-Voice/issues/26)) ([fa78499](https://github.com/coco-research/Coco-Voice/commit/fa784999ee25126b52d793ab9fd6d29c0ea8e120)), closes [#8](https://github.com/coco-research/Coco-Voice/issues/8)
* restart the dictation coordinator after a panic ([#30](https://github.com/coco-research/Coco-Voice/issues/30)) ([0bfb087](https://github.com/coco-research/Coco-Voice/commit/0bfb08737a8f5498ba8067c1681c695518f4e871)), closes [#12](https://github.com/coco-research/Coco-Voice/issues/12)
* run the macOS build scripts from the repo, not a personal path ([#23](https://github.com/coco-research/Coco-Voice/issues/23)) ([c2f6bb3](https://github.com/coco-research/Coco-Voice/commit/c2f6bb319235e71a9ef659ddd3d5038c6bac69d5))
* serialize settings writes and roll back only the failed key ([#28](https://github.com/coco-research/Coco-Voice/issues/28)) ([892bc79](https://github.com/coco-research/Coco-Voice/commit/892bc79cc9ad78619abd103802074d919bcc9687))
* stop a stale shortcut-capture loop when a new capture starts ([#36](https://github.com/coco-research/Coco-Voice/issues/36)) ([e6937cc](https://github.com/coco-research/Coco-Voice/commit/e6937cc939672fa0ecd83e4154bc760d8dc8a3c6)), closes [#19](https://github.com/coco-research/Coco-Voice/issues/19)
* translate the download labels in the progress bar ([197e769](https://github.com/coco-research/Coco-Voice/commit/197e7696e511493a012e10cc25b3b11d9730bc09))
* wait 300ms after the paste key before restoring the clipboard ([212a631](https://github.com/coco-research/Coco-Voice/commit/212a6318ae4c1f442dae9b19bcae045ec86006c8)), closes [#13](https://github.com/coco-research/Coco-Voice/issues/13)
* wait 300ms after the paste key before restoring the clipboard ([#33](https://github.com/coco-research/Coco-Voice/issues/33)) ([212a631](https://github.com/coco-research/Coco-Voice/commit/212a6318ae4c1f442dae9b19bcae045ec86006c8))
* withhold non-commercial and uncleared models, keep upstream attribution ([#63](https://github.com/coco-research/Coco-Voice/issues/63)) ([f8488f5](https://github.com/coco-research/Coco-Voice/commit/f8488f5bc53aac990197dcc1e110bd9a226512e1))

## [0.9.4](https://github.com/coco-research/Coco-Voice/releases/tag/v0.9.4) (2026-07-19)

Earlier versions are described in [GitHub Releases](https://github.com/coco-research/Coco-Voice/releases).
