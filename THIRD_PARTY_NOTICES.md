# 제3자 고지

이 문서는 tokusa 저장소에 들어 있는 제3자 파일과, 소스를 빌드할 때 내려받는 외부 패키지를 구분해 적습니다. 확인일은 모두 2026-12-25입니다.

## 1. 서비스 기호 (저장소에 포함)

**`frontend/service-logos/`의 제3자 로고는 본 프로젝트의 MIT 라이선스 적용 대상에서 제외됩니다. 저작권과 상표권은 각 권리자에게 있습니다.** 이 절은 해당 폴더의 파일이 포함된 경우에만 적용됩니다.

파일은 각 회사의 공식 배포 페이지에서 받았고, 이름만 바꾸었으며 내용(바이트)은 그대로입니다. 공식 페이지에 공개된 자료라는 사실이 이 앱에서의 사용이나 재배포를 허락한다는 뜻은 아닙니다. 이 앱에 대한 개별 허가는 확인하지 못했습니다.

| 파일 | 권리자와 표식 | 배포 페이지와 원본 | 조건 |
|---|---|---|---|
| `claude.png` | Anthropic, Claude Spark | [Press kit](https://www.anthropic.com/press-kit) → [ZIP](https://assets.claude.com/ae59ca4ca194dac9c9dc3bc78c5829468cb0e8af.zip) 안 `Anthropic media resources/Anthropic logos/Claude logos/3 Claude Spark/PNG/Claude Spark - Clay.png` | [Trademark Guidelines](https://assets.claude.com/f7874b435aabdaee5f836e888b4439b9b56a934b.pdf), [Claude Code Legal and compliance](https://code.claude.com/docs/en/legal-and-compliance) |
| `openai-black.png` | OpenAI, 회사 기호 Blossom(검정) | [OpenAI Brand](https://openai.com/brand/) → [ZIP](https://assets.ctfassets.net/kftzwdyauwt9/1HZOG40P2AQ264b9J2jklX/c16adce3ceff2f2c98669a1c5e100dd9/OpenAI-logos.zip) 안 `OpenAI-logos/PNGs/OAI_OpenAI-Blossom_Black.png` | [Trademark Usage Terms](https://openai.com/brand/#usage-terms) |
| `openai-white.png` | OpenAI, 회사 기호 Blossom(흰색) | 같은 ZIP 안 `OpenAI-logos/PNGs/OAI_OpenAI-Blossom_White.png` | 위와 같음 |
| `antigravity.png` | Google, Antigravity 기호 | [Press assets](https://antigravity.google/press/)의 Icon - full color → [PNG](https://antigravity.google/assets/brand/press/antigravity-symbol-full-color.png) | [Product co-branding](https://partnermarketinghub.withgoogle.com/brands/google/use-cases/product-co-branding/) |

| 파일 | SHA-256 |
|---|---|
| `claude.png` | `c7d8415b1edba67e5337d3684b480b563826f07be9e28e10ccc14bf92037ef6d` |
| `openai-black.png` | `9897fc6c24e0dfb8cb81c287f456d7a01a5861066d7f3f93d2392e4e1c9eff38` |
| `openai-white.png` | `21c7057cfbec1b3892b7c3d724c57b914755ca66e4178f331072782cbc86525b` |
| `antigravity.png` | `cecb98e88d6e320db8fc12bcf59ee297ad18e64b28c483e4a66d4a069c2325ea` |

Codex 항목에 쓰는 두 파일은 OpenAI의 회사 기호이며 Codex 전용 로고가 아닙니다.

권리자가 사용 중단을 요청하거나 조건이 바뀌면 이후 버전에서 해당 파일을 빼고 글자로 표시합니다. 이미 배포된 사본과 포크까지 회수할 수는 없습니다. 폴더를 통째로 지우고 다시 빌드해도 앱은 글자(CL, CX, AG)로 동작합니다.

## 2. 앱 아이콘과 화면 그림 (저장소에 포함)

`src-tauri/icons/`의 앱 아이콘과 트레이 그림은 이 프로젝트에서 직접 만든 도안이며 MIT 라이선스가 적용됩니다. 서비스 회사의 기호는 들어 있지 않습니다. 글꼴 파일은 포함하지 않고 Windows에 설치된 글꼴을 씁니다.

## 3. Rust 패키지 (저장소에 포함하지 않음)

외부 패키지의 소스와 실행 파일은 이 저장소에 없습니다. 빌드할 때 Cargo가 `src-tauri/Cargo.lock`에 고정된 버전을 crates.io에서 내려받습니다. 아래는 `x86_64-pc-windows-msvc`로 빌드할 때 쓰는 242개이며, 라이선스는 각 패키지의 `Cargo.toml`에 선언된 값입니다. `OR`은 하나를 고를 수 있다는 뜻이고 `AND`는 모두 지켜야 한다는 뜻입니다.

직접 쓰는 패키지:

| 패키지 | 버전 | 선언된 라이선스 | 용도 |
|---|---|---|---|
| chrono | 0.4.46 | MIT OR Apache-2.0 | 실행 |
| dirs | 5.0.1 | MIT OR Apache-2.0 | 실행 |
| serde | 1.0.230 | MIT OR Apache-2.0 | 실행 |
| serde_json | 1.0.157 | MIT OR Apache-2.0 | 실행 |
| tauri | 2.13.1 | Apache-2.0 OR MIT | 실행 |
| tauri-build | 2.8.1 | Apache-2.0 OR MIT | 빌드 |
| tauri-plugin-single-instance | 2.5.5 | Apache-2.0 OR MIT | 실행 |
| tokio | 1.54.2 | MIT | 실행 |
| windows-sys | 0.59.0 | MIT OR Apache-2.0 | 실행 |

전체:

| 선언된 라이선스 | 개수 | 패키지 |
|---|---|---|
| Apache-2.0 OR MIT | 153 | anyhow 1.0.105, autocfg 1.5.1, base64 0.23.1, bit-set 0.11.1, bit-vec 0.10.2, bitflags 2.13.2, block-buffer 0.12.2, camino 1.2.6, cargo-platform 0.3.3, cargo_toml 1.0.1, cc 1.14.0, cfg-if 1.0.5, chrono 0.4.46, const-oid 0.10.3, cookie 0.18.4, cpufeatures 0.3.2, crc32fast 1.5.6, crossbeam-channel 0.5.17, crossbeam-utils 0.8.23, crypto-common 0.2.2, ctor 1.0.14, deranged 0.5.9, digest 0.11.3, dirs 5.0.1, dirs 7.0.0, dirs-sys 0.4.1, dirs-sys 0.5.0, displaydoc 0.2.7, dtoa 1.0.11, dyn-clone 1.0.20, equivalent 1.0.3, erased-serde 0.4.11, fastrand 2.5.0, fdeflate 0.3.7, find-msvc-tools 0.1.18, flate2 1.1.11, fnv 1.0.7, form_urlencoded 1.2.3, getrandom 0.3.4, getrandom 0.4.4, glob 0.3.4, hashbrown 0.17.2, heck 0.5.0, html5ever 0.40.1, http 1.6.0, hybrid-array 0.4.16, ident_case 1.0.1, idna 1.1.0, idna_adapter 1.2.2, image 0.25.10, indexmap 2.15.0, itoa 1.0.19, json-patch 5.0.0, jsonptr 0.8.2, keyboard-types 0.8.3, libc 0.2.191, lock_api 0.4.14, log 0.4.35, markup5ever 0.40.0, mime 0.3.18, muda 0.22.2, num-conv 0.2.2, num-traits 0.2.19, parking_lot 0.12.5, parking_lot_core 0.9.12, percent-encoding 2.3.2, pin-project-lite 0.2.19, png 0.18.1, powerfmt 0.2.1, proc-macro2 1.0.107, quote 1.0.47, regex 1.13.2, regex-automata 0.4.19, regex-syntax 0.8.12, rustc-hash 2.1.4, rustc_version 0.4.1, scopeguard 1.2.0, semver 1.0.28, serde 1.0.230, serde-untagged 0.1.9, serde_core 1.0.230, serde_derive 1.0.230, serde_derive_internals 0.29.1, serde_json 1.0.157, serde_repr 0.1.21, serde_spanned 1.1.3, serde_with 3.25.0, serde_with_macros 3.25.0, serialize-to-javascript 0.1.2, serialize-to-javascript-impl 0.1.2, servo_arc 0.5.0, sha2 0.11.3, shlex 2.0.1, siphasher 1.0.5, smallvec 1.16.6, socket2 0.6.7, stable_deref_trait 1.2.1, string_cache 0.11.0, string_cache_codegen 0.11.2, syn 2.0.119, syn 3.0.10, tauri 2.13.1, tauri-build 2.8.1, tauri-codegen 2.8.1, tauri-macros 2.8.1, tauri-plugin-single-instance 2.5.5, tauri-runtime 2.13.1, tauri-runtime-wry 2.14.0, tauri-utils 2.11.1, tendril 0.5.1, thiserror 2.0.21, thiserror-impl 2.0.21, time 0.3.55, time-core 0.1.9, time-macros 0.2.32, toml 1.2.3+spec-1.1.0, toml_datetime 1.1.3+spec-1.1.0, toml_parser 1.1.7+spec-1.1.0, toml_writer 1.2.0+spec-1.1.0, tray-icon 0.27.0, typeid 1.0.3, typenum 1.20.1, unicode-segmentation 1.14.0, url 2.5.9, utf8_iter 1.1.0, utf_types 1.0.0, uuid 1.29.3, version_check 0.9.5, web-time 1.1.0, web_atoms 0.3.0, window-vibrancy 0.8.1, windows 0.62.2, windows-collections 0.3.2, windows-core 0.62.2, windows-future 0.3.2, windows-implement 0.60.2, windows-interface 0.59.3, windows-link 0.101.0, windows-link 0.2.1, windows-numerics 0.3.1, windows-result 0.4.1, windows-strings 0.5.1, windows-sys 0.101.0, windows-sys 0.48.0, windows-sys 0.59.0, windows-sys 0.61.2, windows-targets 0.48.5, windows-targets 0.52.6, windows-threading 0.2.1, windows-version 0.1.7, windows_x86_64_msvc 0.48.5, windows_x86_64_msvc 0.52.6, wry 0.58.2 |
| MIT | 42 | bytes 1.12.2, cargo_metadata 0.23.1, cfb 0.14.0, darling 0.24.1, darling_core 0.24.1, darling_macro 0.24.1, derive_more 2.1.1, derive_more-impl 2.1.1, dom_query 0.30.0, embed-resource 3.0.12, ico 0.6.0, infer 0.22.0, mio 1.2.6, new_debug_unreachable 1.0.6, phf 0.14.0, phf_codegen 0.14.0, phf_generator 0.14.0, phf_macros 0.14.0, phf_shared 0.14.0, plist 1.10.5, precomputed-hash 0.1.1, quick-xml 0.42.0, schemars 0.8.22, schemars_derive 0.8.22, simd-adler32 0.3.10, strsim 0.11.1, synstructure 0.14.0, tauri-winres 0.3.7, tokio 1.54.2, tokio-macros 2.7.2, tracing 0.1.44, tracing-attributes 0.1.32, tracing-core 0.1.37, urlpattern 0.6.0, vswhom 0.1.0, vswhom-sys 0.1.3, webview2-com 0.39.1, webview2-com-macros 0.8.1, webview2-com-sys 0.39.1, winnow 1.0.5, winreg 0.56.0, zmij 1.0.23 |
| Unicode-3.0 | 18 | icu_collections 2.4.0, icu_locale_core 2.4.0, icu_normalizer 2.4.0, icu_normalizer_data 2.4.0, icu_properties 2.4.0, icu_properties_data 2.4.0, icu_provider 2.4.0, litemap 0.8.3, potential_utf 0.1.6, tinystr 0.8.5, writeable 0.6.4, yoke 0.8.4, yoke-derive 0.8.4, zerofrom 0.1.8, zerofrom-derive 0.1.8, zerotrie 0.2.5, zerovec 0.11.9, zerovec-derive 0.11.7 |
| MIT OR Unlicense | 7 | aho-corasick 1.1.5, byteorder 1.5.1, byteorder-lite 0.1.0, memchr 2.8.4, same-file 1.0.6, walkdir 2.5.1, winapi-util 0.1.11 |
| Apache-2.0 OR MIT OR Zlib | 5 | bytemuck 1.25.2, miniz_oxide 0.8.9, miniz_oxide 0.9.1, raw-window-handle 0.6.2, static_vcruntime 3.0.0 |
| MPL-2.0 | 5 | cssparser 0.38.0, cssparser-macros 0.7.1, dtoa-short 0.3.5, option-ext 0.2.0, selectors 0.41.0 |
| Apache-2.0 OR BSD-3-Clause | 2 | moxcms 0.8.2, pxfm 0.2.1 |
| BSD-3-Clause | 2 | alloc-no-stdlib 3.0.0, alloc-stdlib 0.3.0 |
| Zlib | 1 | foldhash 0.2.0 |
| (MIT OR Apache-2.0) AND Unicode-3.0 | 1 | unicode-ident 1.0.27 |
| 0BSD OR Apache-2.0 OR MIT | 1 | adler2 2.0.1 |
| Apache-2.0 | 1 | tao 0.38.0 |
| Apache-2.0 AND MIT | 1 | dpi 0.1.2 |
| Apache-2.0 OR CC0-1.0 OR MIT-0 | 1 | dunce 1.0.5 |
| BSD-3-Clause AND MIT | 1 | brotli 9.1.5 |
| BSD-3-Clause OR MIT | 1 | brotli-decompressor 6.4.2 |

- **MPL-2.0**: [cssparser](https://github.com/servo/rust-cssparser) 0.38.0, [cssparser-macros](https://github.com/servo/rust-cssparser) 0.7.1, [dtoa-short](https://github.com/upsuper/dtoa-short) 0.3.5, [option-ext](https://github.com/soc/option-ext.git) 0.2.0, [selectors](https://github.com/servo/stylo) 0.41.0. 수정하지 않고 사용합니다.
- **패키지에 라이선스 전문 파일이 없는 것**: alloc-stdlib 0.3.0, selectors 0.41.0, webview2-com 0.39.1, webview2-com-macros 0.8.1, webview2-com-sys 0.39.1. 라이선스는 `Cargo.toml`의 선언으로만 확인했습니다.
- **Microsoft WebView2 로더**: `webview2-com-sys`에는 Microsoft의 WebView2 SDK 로더가 들어 있습니다. SDK에는 별도의 [Microsoft 라이선스](https://www.nuget.org/packages/Microsoft.Web.WebView2/1.0.3537.50/License)(BSD 형식)가 적용됩니다. 패키지에 든 로더의 SDK 버전은 확인하지 못했습니다.

이 저장소는 소스만 제공하므로 위 패키지의 라이선스 전문을 싣지 않습니다. 빌드한 실행 파일을 다른 사람에게 배포하려면 포함된 패키지의 저작권 표시와 라이선스 전문을 함께 제공해야 하는지 직접 확인하세요.

목록은 다음 명령으로 다시 확인할 수 있습니다.

```powershell
cargo tree --locked --manifest-path src-tauri/Cargo.toml --target x86_64-pc-windows-msvc -e normal,build --prefix none --format "{p} {l}"
```

## 4. 함께 쓰는 프로그램 (저장소에 포함하지 않음)

Codex CLI, Antigravity CLI, Claude Code, Microsoft Edge WebView2 런타임은 사용자가 따로 설치하며 각 회사의 약관과 라이선스를 따릅니다.
