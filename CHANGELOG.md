# Changelog

## [1.7.4](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.7.3...v1.7.4) (2026-12-28)


### 📦 Dependencies

* bump fancy-regex from 0.21.0 to 0.22.0 ([#100](https://github.com/amodelaweb/proton-mail-mcp/issues/100)) ([3ce16fa](https://github.com/amodelaweb/proton-mail-mcp/commit/3ce16fa3272c3be82bf6714f83a157c60212d8ee))
* bump the patch-and-minor group with 7 updates ([#99](https://github.com/amodelaweb/proton-mail-mcp/issues/99)) ([9c87622](https://github.com/amodelaweb/proton-mail-mcp/commit/9c87622d9fa1794721d4a1de3e2e5f5f5e551437))

## [1.7.3](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.7.2...v1.7.3) (2026-12-28)


### 🐛 Bug Fixes

* **events:** answer polls while a sync runs ([4b93bae](https://github.com/amodelaweb/proton-mail-mcp/commit/4b93baeeb1ac33eabd18b1e8cfeb0a6a928a1381))

## [1.7.2](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.7.1...v1.7.2) (2026-12-24)


### 🐛 Bug Fixes

* bump ammonia for RUSTSEC-2026-0716 ([#94](https://github.com/amodelaweb/proton-mail-mcp/issues/94)) ([457cf47](https://github.com/amodelaweb/proton-mail-mcp/commit/457cf477405867ea3ca075ecb067aaf84ab3b2bf))


### 📦 Dependencies

* bump htmd from 0.7.0 to 0.8.0 ([#92](https://github.com/amodelaweb/proton-mail-mcp/issues/92)) ([b5c3e9d](https://github.com/amodelaweb/proton-mail-mcp/commit/b5c3e9d8a182a3d8cf5bad471a0dce1c2f5b7af0))
* bump the patch-and-minor group with 4 updates ([#91](https://github.com/amodelaweb/proton-mail-mcp/issues/91)) ([2e848ba](https://github.com/amodelaweb/proton-mail-mcp/commit/2e848bad689ff0e8182a056c4aeb9526a39116e1))

## [1.7.1](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.7.0...v1.7.1) (2026-12-20)


### ⚡ Performance

* keep backfilling while the mailbox is idle ([#88](https://github.com/amodelaweb/proton-mail-mcp/issues/88)) ([dcde3b9](https://github.com/amodelaweb/proton-mail-mcp/commit/dcde3b92763bb879ce28711c21f9efbe9845e296))

## [1.7.0](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.6.0...v1.7.0) (2026-12-20)


### ✨ Features

* backfill the store; search attachment text ([#86](https://github.com/amodelaweb/proton-mail-mcp/issues/86)) ([ac4f5f8](https://github.com/amodelaweb/proton-mail-mcp/commit/ac4f5f8afa8ee4945fab6a3013ca5ef2e640dbfb))

## [1.6.0](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.5.7...v1.6.0) (2026-12-20)


### ✨ Features

* read synced messages from the local store ([#84](https://github.com/amodelaweb/proton-mail-mcp/issues/84)) ([503fca0](https://github.com/amodelaweb/proton-mail-mcp/commit/503fca09de0dcd674e7c53994e9350000deb2234))

## [1.5.7](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.5.6...v1.5.7) (2026-12-20)


### ⚡ Performance

* index each message once, views as UIDs ([#82](https://github.com/amodelaweb/proton-mail-mcp/issues/82)) ([938ac03](https://github.com/amodelaweb/proton-mail-mcp/commit/938ac034bf416c13ee151d56220116bbf90bca35))

## [1.5.6](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.5.5...v1.5.6) (2026-12-20)


### 🐛 Bug Fixes

* bound memory, forward reads, listing ids ([#78](https://github.com/amodelaweb/proton-mail-mcp/issues/78)) ([2391055](https://github.com/amodelaweb/proton-mail-mcp/commit/239105584633bee66fa0e3bfe074fec599a48d38))


### ⚡ Performance

* index reads never wait for writes ([#80](https://github.com/amodelaweb/proton-mail-mcp/issues/80)) ([a0ac3b6](https://github.com/amodelaweb/proton-mail-mcp/commit/a0ac3b6bf23e328fb4e18404327cae0e3d3db190))
* keep thread ranking stats with the graph ([#81](https://github.com/amodelaweb/proton-mail-mcp/issues/81)) ([9ed9014](https://github.com/amodelaweb/proton-mail-mcp/commit/9ed901471771dce0fba60f3e0fa4604d80f00bae))

## [1.5.5](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.5.4...v1.5.5) (2026-12-20)


### 🐛 Bug Fixes

* hand over the file when PDF text fails ([#76](https://github.com/amodelaweb/proton-mail-mcp/issues/76)) ([d974483](https://github.com/amodelaweb/proton-mail-mcp/commit/d974483e79eff9f12f518a954a83a1d579339d75))


### 📚 Documentation

* add the mcpservers.org badge ([#75](https://github.com/amodelaweb/proton-mail-mcp/issues/75)) ([813fe11](https://github.com/amodelaweb/proton-mail-mcp/commit/813fe116714504304012b65160b93f71e7e2fe18))

## [1.5.4](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.5.3...v1.5.4) (2026-12-20)


### 🐛 Bug Fixes

* read views from real copies; slow opens ok ([#73](https://github.com/amodelaweb/proton-mail-mcp/issues/73)) ([873b138](https://github.com/amodelaweb/proton-mail-mcp/commit/873b13860a65a0b0b964c4ce5043b2f35ff3d01c))

## [1.5.3](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.5.2...v1.5.3) (2026-12-19)


### 🐛 Bug Fixes

* keep refresh state per account ([#71](https://github.com/amodelaweb/proton-mail-mcp/issues/71)) ([4760071](https://github.com/amodelaweb/proton-mail-mcp/commit/47600714233887cd98c19f6f06b80ea51a48977f))

## [1.5.2](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.5.1...v1.5.2) (2026-12-19)


### 🐛 Bug Fixes

* reconcile covered history without reopening ([#69](https://github.com/amodelaweb/proton-mail-mcp/issues/69)) ([df2c36b](https://github.com/amodelaweb/proton-mail-mcp/commit/df2c36b3333f3100a59f541cf741f714dcb15239))

## [1.5.1](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.5.0...v1.5.1) (2026-12-18)


### 🐛 Bug Fixes

* bound every step of a message read ([#67](https://github.com/amodelaweb/proton-mail-mcp/issues/67)) ([a6f3617](https://github.com/amodelaweb/proton-mail-mcp/commit/a6f3617630902de136ce8d5d8d8741ed7246f9db))

## [1.5.0](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.4.0...v1.5.0) (2026-12-18)


### ✨ Features

* deliver attachments as links, files or pages ([#64](https://github.com/amodelaweb/proton-mail-mcp/issues/64)) ([9e303bf](https://github.com/amodelaweb/proton-mail-mcp/commit/9e303bf7d06c6cbda08fca08b02181dc0db517ae))
* list prompts, resources and templates before setup ([#57](https://github.com/amodelaweb/proton-mail-mcp/issues/57)) ([fdf5725](https://github.com/amodelaweb/proton-mail-mcp/commit/fdf572500624dcfd3105e161ca9a507770647cab))


### 🐛 Bug Fixes

* check Sent before reporting a send failed ([#61](https://github.com/amodelaweb/proton-mail-mcp/issues/61)) ([527104b](https://github.com/amodelaweb/proton-mail-mcp/commit/527104b939af873274ab0551e8d6adf63363d243))
* confirm a timed-out move before answering ([#59](https://github.com/amodelaweb/proton-mail-mcp/issues/59)) ([ec26b88](https://github.com/amodelaweb/proton-mail-mcp/commit/ec26b8822829209b3ad89cd1a5cc21d0457e18c6))
* give interactive calls priority over sync ([#63](https://github.com/amodelaweb/proton-mail-mcp/issues/63)) ([4e2db4d](https://github.com/amodelaweb/proton-mail-mcp/commit/4e2db4d1d3d731bb30c831dd274145ac5558c978))

## [1.4.0](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.3.8...v1.4.0) (2026-12-18)


### ✨ Features

* ship an Agent Plugins manifest and mcp.json ([#54](https://github.com/amodelaweb/proton-mail-mcp/issues/54)) ([ceb9da2](https://github.com/amodelaweb/proton-mail-mcp/commit/ceb9da27d8b42548569b526a3bdf920632c1fd60))


### 🐛 Bug Fixes

* build Linux binaries for glibc 2.28 ([#55](https://github.com/amodelaweb/proton-mail-mcp/issues/55)) ([f5da597](https://github.com/amodelaweb/proton-mail-mcp/commit/f5da5979267bc7cb93ab86d1029bf11c3c7aa3e1))


### 📚 Documentation

* add the mcprush badge and install option ([#52](https://github.com/amodelaweb/proton-mail-mcp/issues/52)) ([94fcaa8](https://github.com/amodelaweb/proton-mail-mcp/commit/94fcaa8481c95dd3f8e89fd3f52b06ddc885e0fd))

## [1.3.8](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.3.7...v1.3.8) (2026-12-18)


### 📚 Documentation

* add CI and release badges to the README ([#48](https://github.com/amodelaweb/proton-mail-mcp/issues/48)) ([51beca3](https://github.com/amodelaweb/proton-mail-mcp/commit/51beca32685e097952717391720257714ce9be86))

## [1.3.7](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.3.6...v1.3.7) (2026-12-18)


### 🐛 Bug Fixes

* finish catch-ups before the first index is done ([#44](https://github.com/amodelaweb/proton-mail-mcp/issues/44)) ([0e4ea8f](https://github.com/amodelaweb/proton-mail-mcp/commit/0e4ea8f370bf521dab65d1c24e26dc7d20d24858))

## [1.3.6](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.3.5...v1.3.6) (2026-12-17)


### 📚 Documentation

* add two emoji to the README ([#41](https://github.com/amodelaweb/proton-mail-mcp/issues/41)) ([74db3ac](https://github.com/amodelaweb/proton-mail-mcp/commit/74db3ac402f79ce4d6008b435e53ea0d923b7515))
* make the CLI reference friendlier ([#43](https://github.com/amodelaweb/proton-mail-mcp/issues/43)) ([27babbb](https://github.com/amodelaweb/proton-mail-mcp/commit/27babbb43df3892617f4b1bfe76f73a7855b052c))
* make the README friendlier to new users ([#39](https://github.com/amodelaweb/proton-mail-mcp/issues/39)) ([f03e68a](https://github.com/amodelaweb/proton-mail-mcp/commit/f03e68a1679b21cb5575b52ccde37900f190737f))
* make the user guides friendlier ([#42](https://github.com/amodelaweb/proton-mail-mcp/issues/42)) ([2334075](https://github.com/amodelaweb/proton-mail-mcp/commit/233407561d4ef0ac7b60356bc8546a34bc7b0ec3))

## [1.3.5](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.3.4...v1.3.5) (2026-12-17)


### ⚡ Performance

* list only real attachments in summaries ([#37](https://github.com/amodelaweb/proton-mail-mcp/issues/37)) ([9e4df63](https://github.com/amodelaweb/proton-mail-mcp/commit/9e4df63d01a6fe88489dafaf64d50e5633b22ba6))

## [1.3.4](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.3.3...v1.3.4) (2026-12-17)


### 🐛 Bug Fixes

* bound every settle; sync all folders with * ([#35](https://github.com/amodelaweb/proton-mail-mcp/issues/35)) ([e5f2f5a](https://github.com/amodelaweb/proton-mail-mcp/commit/e5f2f5a786edeb9cf120ef09429d22873b1f52e9))

## [1.3.3](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.3.2...v1.3.3) (2026-12-17)


### ⚡ Performance

* bound all-folder searches, compact output ([#33](https://github.com/amodelaweb/proton-mail-mcp/issues/33)) ([68e7504](https://github.com/amodelaweb/proton-mail-mcp/commit/68e7504ea9c8c12df9e2168d1f5513f4cf32d5e4))

## [1.3.2](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.3.1...v1.3.2) (2026-12-16)


### 🐛 Bug Fixes

* **tools:** add HTML quote to plain-text replies ([#30](https://github.com/amodelaweb/proton-mail-mcp/issues/30)) ([2cfa542](https://github.com/amodelaweb/proton-mail-mcp/commit/2cfa5423ea3e8b76eaf3cd31ef3d7e090a627ad9))


### ⚡ Performance

* **mail:** schedule reads before background sync ([#29](https://github.com/amodelaweb/proton-mail-mcp/issues/29)) ([c2ba5d4](https://github.com/amodelaweb/proton-mail-mcp/commit/c2ba5d4aec5082ef84887d46944ab231fa945f25))

## [1.3.1](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.3.0...v1.3.1) (2026-12-16)


### ⚡ Performance

* fast reads for search and labels ([#27](https://github.com/amodelaweb/proton-mail-mcp/issues/27)) ([efda2b3](https://github.com/amodelaweb/proton-mail-mcp/commit/efda2b3a1c849f87b28bdd071a8fce0f6f15eccc))

## [1.3.0](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.2.0...v1.3.0) (2026-12-16)


### ✨ Features

* **mcp:** support MCP 2026-07-28 beside older revisions ([#22](https://github.com/amodelaweb/proton-mail-mcp/issues/22)) ([57a6114](https://github.com/amodelaweb/proton-mail-mcp/commit/57a6114e124ffb3beab7159dc8d508c9fc03f034))

## [1.2.0](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.1.1...v1.2.0) (2026-12-16)


### ✨ Features

* **security:** mark mail text as untrusted for the model ([#20](https://github.com/amodelaweb/proton-mail-mcp/issues/20)) ([f5f4ba8](https://github.com/amodelaweb/proton-mail-mcp/commit/f5f4ba8b401349833f8fb551413769a4dd0c316e))
* **tools:** add mail watches and MCP mail events ([#19](https://github.com/amodelaweb/proton-mail-mcp/issues/19)) ([c4e04f8](https://github.com/amodelaweb/proton-mail-mcp/commit/c4e04f8c09cb6600daafa71a773a79db5f761cb2))
* **tools:** show mail inside Claude with MCP Apps ([#21](https://github.com/amodelaweb/proton-mail-mcp/issues/21)) ([4555c97](https://github.com/amodelaweb/proton-mail-mcp/commit/4555c9750ab208b9140e45b04402f552aadce236))


### 🐛 Bug Fixes

* **imap:** listing hasAttachments matches the full message ([#24](https://github.com/amodelaweb/proton-mail-mcp/issues/24)) ([ce26fcb](https://github.com/amodelaweb/proton-mail-mcp/commit/ce26fcb54d0e7b3ffd7c155f31e1414206b208da))

## [1.1.1](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.1.0...v1.1.1) (2026-12-15)


### 🐛 Bug Fixes

* **release:** build tags whose Cargo.lock lags the version ([#17](https://github.com/amodelaweb/proton-mail-mcp/issues/17)) ([b3e1561](https://github.com/amodelaweb/proton-mail-mcp/commit/b3e15611a36a64d4e6a63c0437aa3e9839a70d9b))

## [1.1.0](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.0.1...v1.1.0) (2026-12-15)


### ✨ Features

* **http:** URL-only OAuth setup with a pre-registered client ([#15](https://github.com/amodelaweb/proton-mail-mcp/issues/15)) ([199a3ed](https://github.com/amodelaweb/proton-mail-mcp/commit/199a3ed88f66ab9cb68e09d7890fb4976e815b3a))

## [1.0.1](https://github.com/amodelaweb/proton-mail-mcp/compare/v1.0.0...v1.0.1) (2026-12-15)


### 📚 Documentation

* add a few emojis to the README ([#10](https://github.com/amodelaweb/proton-mail-mcp/issues/10)) ([9924ff6](https://github.com/amodelaweb/proton-mail-mcp/commit/9924ff6a0f001843ac01be1fb21c38af68a9ad2f))

## 1.0.0 (2026-12-15)


### ✨ Features

* initial release of proton-mail-mcp ([4486d67](https://github.com/amodelaweb/proton-mail-mcp/commit/4486d67037d68a344718585312c9bde7382452dd))


### 🐛 Bug Fixes

* **extract:** build the PDF renderer on Windows ([523f5f6](https://github.com/amodelaweb/proton-mail-mcp/commit/523f5f635155edf0a850cbeca7da7f28f27e9911))


### 📦 Dependencies

* upgrade every dependency to its latest version ([a1f1d5c](https://github.com/amodelaweb/proton-mail-mcp/commit/a1f1d5c1736928859b702990150310528c242c96))
