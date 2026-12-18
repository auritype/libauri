SHELL := /bin/bash
.SHELLFLAGS := -eu -o pipefail -c

# ---------------------------------------------------------------------------
# 安装路径（本地调试）
# ---------------------------------------------------------------------------
PREFIX        ?= /usr

# Debian/Ubuntu：dpkg multiarch。没有 dpkg 的 RPM 系统（Fedora / openEuler）
# 把 64 位库放在 $(PREFIX)/lib64。开发安装与 .deb / .rpm 落到同一组路径。
DEB_HOST_MULTIARCH ?= $(shell dpkg-architecture -qDEB_HOST_MULTIARCH 2>/dev/null)

ifneq ($(DEB_HOST_MULTIARCH),)
    LIBDIR    ?= $(PREFIX)/lib/$(DEB_HOST_MULTIARCH)
else ifneq ($(wildcard $(PREFIX)/lib64),)
    LIBDIR    ?= $(PREFIX)/lib64
else
    LIBDIR    ?= $(PREFIX)/lib
endif

LIBEXEC           ?= $(PREFIX)/libexec
DATADIR           ?= $(PREFIX)/share/auritype
SYSTEMD_USER_DIR  ?= $(PREFIX)/lib/systemd/user

# ---------------------------------------------------------------------------
# Rust 构建参数
# ---------------------------------------------------------------------------
LIB_NAME      := libauri.so
LIB_SONAME    := libauri.so.1

RUNTIME_DIR   := .
CARGO_MANIFEST := $(RUNTIME_DIR)/Cargo.toml

BUILD_ROOT    := $(CURDIR)/target
# 单一构建目录：与 cargo 默认的 ./target 一致（跨编译时 cargo --target
# 自带 target/<triple>/ 子目录），make 手工 cargo 与 IDE/rust-analyzer
# 共用同一份产物，不再按 multiarch 另开一份 target 子树。
# 用 = 而不是 ?=：命令行仍可覆盖（debian/rules 会传入）；忽略的只是
# 环境里残留/误设的 CARGO_TARGET_DIR（IDE / 沙箱会把它指走），
# 本机缺省值与 cargo 自身缺省相同。
CARGO_TARGET_DIR = $(BUILD_ROOT)
CARGO_HOME    ?= $(HOME)/.cargo

# Release 带调试符号，方便 gdb / rust-gdb。
# 不用 override：packaging/debian/rules 用命令行覆盖这两项
# （nodbg → CARGO_PROFILE_RELEASE_DEBUG=false，打包关闭增量）。
export CARGO_PROFILE_RELEASE_DEBUG := true
# 开启增量编译加速开发循环
export CARGO_INCREMENTAL ?= 1

export CARGO_TARGET_DIR
export CARGO_HOME

# 【新增】允许通过环境变量指定 cargo 二进制路径，默认为 cargo
CARGO ?= cargo

CARGO_JOBS ?=

# 交叉编译与输出目录。同样不用 override，供 debian/rules 在命令行注入
# CARGO_TARGET_DIR / CARGO_OUT_DIR / CARGO_TARGET_FLAG / CARGO_LINKER_FLAG
# （Debian 的 cargo triple 与 GNU 类型不同，链接器不能从 RUST_TARGET 推导）。
CARGO_TARGET_FLAG :=
CARGO_LINKER_FLAG :=
CARGO_OUT_DIR     := $(CARGO_TARGET_DIR)/release
ifneq ($(RUST_TARGET),)
    CARGO_TARGET_FLAG := --target $(RUST_TARGET)
    CARGO_LINKER_FLAG := -C linker=$(RUST_TARGET)-gcc
    CARGO_OUT_DIR     := $(CARGO_TARGET_DIR)/$(RUST_TARGET)/release
endif

LIB_PATH := $(CARGO_OUT_DIR)/$(LIB_NAME)
PERSONALIZATIOND_BIN := $(CARGO_OUT_DIR)/auritype-personalizationd
# ADR-0019 可选云端 sidecar（不在默认 build 内；libauri 不得依赖它）
CLOUD_HELPER_BIN := $(CARGO_OUT_DIR)/auritype-cloud-helper

# 头文件
AURI_INCLUDE_DIR := $(PREFIX)/include/auri
AURI_HEADER      := $(RUNTIME_DIR)/c-abi/include/auri.h

.DEFAULT_GOAL := help
.DELETE_ON_ERROR:

.PHONY: help build check test test-fast lexicon-dev lexicon-dev-pinyin lexicon-dev-wubi lexicon-build-pinyin lexicon-audit lexicon-build-wubi emoji-catalog symbol-catalog gate-lexicon install uninstall reload clean distclean check-soname cloud-helper check-no-cloud FORCE

help:
	@echo "Usage: make [target]"
	@echo ""
	@echo "Targets:"
	@echo "  build         Compile $(LIB_NAME) (release, with debuginfo)"
	@echo "  check         Fast syntax & type checking without linking (cargo check)"
	@echo "  test          Full gate: workspace + auri/auri-decoder (real lexicons, serial tail)"
	@echo "  test-fast     Smoke gate: same commands with AURI_LEXICON_ROOT= (no lexicon loads)"
	@echo "  lexicon-build-pinyin  Wipe OUT/pinyin and write generation 1"
	@echo "                vars: INPUT=<dir> / CORPUS_ROOT=<root> [OUT=<root>]"
	@echo "                default OUT=data/lexicons; corpus auto-discovered at ../auritype-corpus"
	@echo "  lexicon-build-wubi  Wipe OUT/wubi86 and OUT/wubi98, then write generation 1"
	@echo "                vars: INPUT=<dir> / CORPUS_ROOT=<root> [OUT=<root>]"
	@echo "                default OUT=data/lexicons; corpus auto-discovered at ../auritype-corpus"
	@echo "  emoji-catalog   Regenerate tracked data/emoji/emoji.bin from corpus emoji.toml"
	@echo "  symbol-catalog  Regenerate tracked data/symbol/symbol.bin from corpus emoji inputs"
	@echo "  lexicon-audit Verify + audit OUT/pinyin (SHA-256, code order, readings)"
	@echo "  gate-lexicon  Full release gate on OUT (scripts/gate-lexicon.sh)"
	@echo "  install       Install lib, daemon, units, and common data to \$$PREFIX（开发路径，deb/rpm 通用）"
	@echo "  uninstall     Remove files installed by 'make install'（不随 clean/distclean）"
	@echo "  reload        Reinstall and refresh ldconfig cache"
	@echo "  check-soname  Verify DT_SONAME of built library"
	@echo "  cloud-helper  Build optional auritype-cloud-helper (package auri-cloud-helper, ADR-0019)"
	@echo "  fetch           Download lexicons + Cargo crates (shared cache, mirror-aware;"
	@echo "                reuses sibling auritype-data/system lexicons when present)"
	@echo "  check-no-cloud Gate: libauri has no cloud/network/secret-service deps (ADR-0019)"
	@echo "  clean         Remove cargo build dir + tool __pycache__ (dist/ and fetched lexicons kept)"
	@echo "  distclean     clean + remove dist/ packages and fetched/generated lexicons (fresh-clone state)"
	@echo ""
	@echo "  debs/rpms       打 Debian/RPM 分包到 dist/packages、dist/rpms"
	@echo "  check-version   Verify VERSION <-> packaging/debian/changelog"

# ---------------------------------------------------------------------------
# 构建规则
# ---------------------------------------------------------------------------

build: $(LIB_PATH) $(PERSONALIZATIOND_BIN)

# 利用 FORCE 将依赖检测完全交给 Cargo
# Cargo 内置极高效的指纹比对机制（未修改代码时耗时 < 0.1秒）
# 相比 Make find，能精准覆盖 build.rs、过程宏生成代码、环境变量与 C 头文件变动
$(LIB_PATH): FORCE
	@mkdir -p "$(CARGO_TARGET_DIR)"
	# 【修改】使用 $(CARGO) 变量代替硬编码的 cargo
	$(CARGO) rustc \
		--manifest-path "$(CARGO_MANIFEST)" \
		--release \
		-p auri \
		--locked \
		--lib \
		--crate-type cdylib \
		$(CARGO_JOBS) \
		$(CARGO_TARGET_FLAG) \
		-- \
		$(CARGO_LINKER_FLAG) \
		-C link-arg=-Wl,-soname,$(LIB_SONAME)
	@test -f "$(LIB_PATH)" || { \
		echo "ERROR: cargo did not produce $(LIB_PATH)" >&2; \
		exit 1; \
	}
	@echo "Built: $(LIB_PATH)"

# 每 UID 个性化服务（单 writer）。与 lib 同一 CARGO_TARGET_DIR/CARGO_HOME。
$(PERSONALIZATIOND_BIN): FORCE
	@mkdir -p "$(CARGO_TARGET_DIR)"
	$(CARGO) build \
		--manifest-path "$(CARGO_MANIFEST)" \
		--release \
		-p auri-personalizationd \
		--locked \
		$(CARGO_JOBS) \
		$(CARGO_TARGET_FLAG)
	@test -f "$(PERSONALIZATIOND_BIN)" || { \
		echo "ERROR: cargo did not produce $(PERSONALIZATIOND_BIN)" >&2; \
		exit 1; \
	}
	@echo "Built: $(PERSONALIZATIOND_BIN)"

# ADR-0019：可选云端 sidecar（HTTPS + Secret Service 凭证）。不进 libauri，不进默认 build。
cloud-helper: FORCE
	@mkdir -p "$(CARGO_TARGET_DIR)"
	$(CARGO) build \
		--manifest-path "$(CARGO_MANIFEST)" \
		--release \
		-p auri-cloud-helper \
		--locked \
		$(CARGO_JOBS) \
		$(CARGO_TARGET_FLAG)
	@test -f "$(CLOUD_HELPER_BIN)" || { \
		echo "ERROR: cargo did not produce $(CLOUD_HELPER_BIN)" >&2; \
		exit 1; \
	}
	@echo "Built: $(CLOUD_HELPER_BIN)"

check-no-cloud:
	bash $(PRODUCT_SCRIPTS)/check-libauri-no-cloud.sh

# 开发时快速检查语法/类型（不触发动态库编译与链接，速度极快）
check:
	# 【修改】使用 $(CARGO) 变量
	$(CARGO) check \
		--manifest-path "$(CARGO_MANIFEST)" \
		-p auri \
		$(CARGO_TARGET_FLAG)

# ---------------------------------------------------------------------------
# 测试
# ---------------------------------------------------------------------------
# - 两段式：crate 并行；auri / auri-decoder 因 env 全局态（set_var）与帧锁
#   必须 --test-threads=1（解除方案见 BACKLOG）。
# - 词典全保真：默认走仓库 data/lexicons（进程级缓存，每进程首加载 ~6s）；
#   test-fast 用 AURI_LEXICON_ROOT= 显式空串禁用（冒烟，秒级）。
# - 本仓 data/lexicons 缺失时自动复用本机已有词库（同级 auritype-data 的
#   lexicons/，或系统 /usr/share/auritype/lexicons），开发机只
#   下载一份；显式设置的 AURI_LEXICON_ROOT（含空串）不被覆盖。
# - unset CARGO_HOME：复用 ~/.cargo 缓存（避免沙箱/IDE 残留值指偏）；
#   CARGO_TARGET_DIR 与 make build 共用 ./target 默认值，无需再 unset。
test:
	@if [ -z "$${AURI_LEXICON_ROOT+x}" ] && [ ! -f "$(CURDIR)/data/lexicons/pinyin/segments/base-1.alx" ]; then \
	  for d in "$(CURDIR)/../auritype-data/lexicons" "/usr/share/auritype/lexicons"; do \
	    if [ -f "$$d/pinyin/manifest.json" ] && [ -f "$$d/pinyin/segments/base-1.alx" ]; then \
	      echo "== lexicons: reuse $$d (run 'make fetch-lexicons' to copy into data/lexicons) =="; \
	      export AURI_LEXICON_ROOT="$$d"; break; \
	    fi; \
	  done; \
	fi; \
	unset CARGO_HOME; \
	$(CARGO) test --workspace --exclude auri --exclude auri-decoder && \
	$(CARGO) test -p auri -p auri-decoder -- --test-threads=1

test-fast:
	unset CARGO_HOME; AURI_LEXICON_ROOT= $(CARGO) test --workspace --exclude auri --exclude auri-decoder
	unset CARGO_HOME; AURI_LEXICON_ROOT= $(CARGO) test -p auri -p auri-decoder -- --test-threads=1

# ---------------------------------------------------------------------------
# 词库构建（AURILEX 单段）
# ---------------------------------------------------------------------------
# 发布根 `<OUT>/<码空间>/{manifest.json, segments/base-1.alx}`。
# 14 个语料文件合成一个拼音段（带声调/异读）。build 目标先删码空间，再写第 1 代。
#   make lexicon-build-pinyin [OUT=<root>]   # 默认 ../auritype-corpus/wanxiang/dicts
#   make lexicon-build-wubi   [OUT=<root>]   # 默认 ../auritype-corpus/wubi
# 两个 build 目标默认 OUT=data/lexicons，先删对应码空间再写第 1 代。
# 命令行 OUT= 改写到别的发布根，同样先删该根下的码空间。
# 之后可用 `make gate-lexicon OUT=...`（或 scripts/gate-lexicon.sh）跑完整发布门禁。
# 产品原始语料不发布，只在仓外私有目录 auritype-corpus（与本仓、auritype-data 同级）；
# 输入文件的上游来源与 SHA-256 登记在 auritype-data 的 data-manifest.json build_input。
# 未传 INPUT 时自动发现 $(CORPUS_ROOT)，缺失回退仓内夹具（目标会失败并提示）；
# CORPUS_ROOT= / AURITYPE_CORPUS_SRC 改语料根，INPUT= 显式指定时两目标共用（旧约定）。
# 拼音与五笔各用自己的目录：一个目录只服务正在跑的那个目标。
CORPUS_ROOT ?= $(or $(AURITYPE_CORPUS_SRC),$(CURDIR)/../auritype-corpus)
PINYIN_CORPUS := $(CORPUS_ROOT)/wanxiang/dicts
WUBI_CORPUS   := $(CORPUS_ROOT)/wubi
PINYIN_INPUT  := $(if $(INPUT),$(INPUT),$(if $(wildcard $(PINYIN_CORPUS)/*.dict.yaml),$(PINYIN_CORPUS),$(CURDIR)/data/fixtures/dicts))
WUBI_INPUT    := $(if $(INPUT),$(INPUT),$(if $(wildcard $(WUBI_CORPUS)/wubi98.dict.yaml),$(WUBI_CORPUS),$(CURDIR)/data/fixtures/dicts))
# 五笔 LICENSE/README 的规范副本在发布仓 auritype-data，构建时一并拷入产物根（勿在本仓另存副本）。
DATA_SRC ?= $(or $(AURITYPE_DATA_SRC),$(CURDIR)/../auritype-data)
# emoji/符号目录原始料同属仓外 auritype-corpus（emoji.toml 等）；产物入库追踪。
EMOJI_RAW := $(CORPUS_ROOT)/emoji
# 排除项：非拼音码（简拼/T9）、中英混输、错音表、方言 —— 与规范 §7 的纳入清单互补
EXCLUDE ?= abbrev,t9_abbrev,mixed,cuoyin,fangyan
# lexicon-* 配方显式 CARGO_TARGET_DIR=$(BUILD_ROOT)，cargo 写入 $(BUILD_ROOT)/release（与默认 ./target 一致）。
CONVERT_BIN := $(BUILD_ROOT)/release/auritype-convert
DEV_LEXICON := $(CURDIR)/data/lexicons
OUT     ?= $(DEV_LEXICON)

# 脚本就在本仓 scripts/。
PRODUCT_SCRIPTS := $(CURDIR)/scripts

# 五笔语料目录即 WUBI_INPUT（未传 INPUT 时自动发现 $(WUBI_CORPUS)，与拼音各跑各的目录）。
# 需要：wubi86.chars.dict.yaml、wubi86.words.dict.yaml、wubi98.dict.yaml、charset/GB18030-27533.txt
WUBI_86_CHARS := $(WUBI_INPUT)/wubi86.chars.dict.yaml
WUBI_86_WORDS := $(WUBI_INPUT)/wubi86.words.dict.yaml
WUBI_98       := $(WUBI_INPUT)/wubi98.dict.yaml
WUBI_COMMON   := $(WUBI_INPUT)/charset/GB18030-27533.txt

define convert_wubi
	CARGO_TARGET_DIR=$(BUILD_ROOT) $(CARGO) build --release -p auritype-lexical-convert
	$(CONVERT_BIN) --code-space wubi86 --input $(WUBI_86_CHARS) --input $(WUBI_86_WORDS) \
	    --output $(1)/wubi86 --report-json $(CURDIR)/target/wubi86-report.json
	$(CONVERT_BIN) --code-space wubi98 --input $(WUBI_98) \
	    --common-charset $(WUBI_COMMON) --freq-source $(WUBI_86_CHARS) \
	    --output $(1)/wubi98 --report-json $(CURDIR)/target/wubi98-report.json
	cp $(DATA_SRC)/lexicons/wubi86/LICENSE $(1)/wubi86/LICENSE
	cp $(DATA_SRC)/lexicons/wubi86/README.md $(1)/wubi86/README.md
	cp $(DATA_SRC)/lexicons/wubi98/LICENSE $(1)/wubi98/LICENSE
	cp $(DATA_SRC)/lexicons/wubi98/README.md $(1)/wubi98/README.md
	CARGO_TARGET_DIR=$(BUILD_ROOT) $(CARGO) run --release -p auri-lexical --example audit_table -- $(1)/wubi86 $(1)/wubi98
endef

define convert_lexicon
	CARGO_TARGET_DIR=$(BUILD_ROOT) $(CARGO) build --release -p auritype-lexical-convert
	$(CONVERT_BIN) --input-dir $(PINYIN_INPUT) --output $(1)/pinyin \
	  --format rime --exclude $(EXCLUDE)
	CARGO_TARGET_DIR=$(BUILD_ROOT) $(CARGO) run --release -p auri-lexical --example audit_lexicon -- $(1)
endef

lexicon-dev lexicon-dev-pinyin:
	@echo "ERROR: $(@) 已改为 lexicon-build-pinyin" >&2
	@exit 1

lexicon-dev-wubi:
	@echo "ERROR: lexicon-dev-wubi 已改为 lexicon-build-wubi" >&2
	@exit 1

# 命令行 OUT= 优先。未传时写回入库树，不用 audit/gate 的默认 ../dist/lexicon。
lexicon-build-pinyin lexicon-build-wubi: OUT = $(DEV_LEXICON)

lexicon-build-pinyin:
	@test -n "$(OUT)" || { echo "ERROR: OUT is empty" >&2; exit 2; }
	@test -n "$$(ls $(PINYIN_INPUT)/*.dict.yaml 2>/dev/null | head -1)" || { \
	  echo "ERROR: PINYIN_INPUT=$(PINYIN_INPUT) has no *.dict.yaml" >&2; \
	  echo "       维护者语料默认在 $(PINYIN_CORPUS)（CORPUS_ROOT=/INPUT= 可覆盖）；公开构建请下载加工词库: make fetch" >&2; \
	  exit 2; \
	}
	rm -rf "$(OUT)/pinyin"
	$(call convert_lexicon,$(OUT))

lexicon-build-wubi:
	@test -n "$(OUT)" || { echo "ERROR: OUT is empty" >&2; exit 2; }
	@test -f "$(WUBI_86_CHARS)" && test -f "$(WUBI_86_WORDS)" \
	  && test -f "$(WUBI_98)" && test -f "$(WUBI_COMMON)" || { \
	  echo "ERROR: WUBI_INPUT=$(WUBI_INPUT) is missing Wubi sources" >&2; \
	  echo "       need wubi86.chars.dict.yaml, wubi86.words.dict.yaml, wubi98.dict.yaml, charset/GB18030-27533.txt" >&2; \
	  echo "       维护者语料默认在 $(WUBI_CORPUS)（CORPUS_ROOT=/INPUT= 可覆盖）；公开构建请下载加工词库: make fetch" >&2; \
	  exit 2; \
	}
	@for f in wubi86/LICENSE wubi86/README.md wubi98/LICENSE wubi98/README.md; do \
	  test -f "$(DATA_SRC)/lexicons/$$f" || { echo "ERROR: missing $(DATA_SRC)/lexicons/$$f (AURITYPE_DATA_SRC= 可覆盖)" >&2; exit 2; }; \
	done
	rm -rf "$(OUT)/wubi86" "$(OUT)/wubi98"
	$(call convert_wubi,$(OUT))

# emoji/symbol 目录构建：原始料在仓外 auritype-corpus/emoji，产物
# data/emoji/emoji.bin 与 data/symbol/symbol.bin 入库追踪（勿手改）。
emoji-catalog:
	@test -f "$(EMOJI_RAW)/emoji.toml" || { echo "ERROR: missing $(EMOJI_RAW)/emoji.toml (AURITYPE_CORPUS_SRC= 可覆盖)" >&2; exit 2; }
	$(CARGO) run --release -p auri-emoji-pack -- --input $(EMOJI_RAW)/emoji.toml --output $(CURDIR)/data/emoji/emoji.bin

symbol-catalog:
	@test -f "$(EMOJI_RAW)/emoji.toml" && test -f "$(EMOJI_RAW)/emoji-map.txt" || { echo "ERROR: missing emoji raw corpus in $(EMOJI_RAW) (AURITYPE_CORPUS_SRC= 可覆盖)" >&2; exit 2; }
	python3 $(CURDIR)/tools/symbol-pack/import_emoji.py
	$(CARGO) run --release -p auri-symbol-pack -- --input $(CURDIR)/tools/symbol-pack/examples/symbols.toml --output $(CURDIR)/data/symbol/symbol.bin

lexicon-audit:
	CARGO_TARGET_DIR=$(BUILD_ROOT) $(CARGO) run --release -p auri-lexical --example audit_lexicon -- $(OUT)

gate-lexicon:
	bash $(PRODUCT_SCRIPTS)/gate-lexicon.sh $(OUT)

check-soname: build
	@soname=$$(readelf -d "$(LIB_PATH)" \
		| sed -E -n 's/.*\(SONAME\)[^[]*\[([^]]+)\].*/\1/p'); \
	if [ -z "$$soname" ]; then \
		echo "ERROR: Missing DT_SONAME in $(LIB_PATH)" >&2; \
		exit 1; \
	fi; \
	if [ "$$soname" != "$(LIB_SONAME)" ]; then \
		echo "ERROR: Expected SONAME '$(LIB_SONAME)', got '$$soname'" >&2; \
		exit 1; \
	fi; \
	echo "SONAME OK: $$soname"

# ---------------------------------------------------------------------------
# 安装（本地调试，需要写权限，通常 sudo）
# ---------------------------------------------------------------------------
install:
	@if [ "$$(id -u)" -ne 0 ] && [ -z "$(DESTDIR)" ]; then \
		echo "ERROR: run 'make build' as yourself, then 'sudo make install'" >&2; \
		exit 1; \
	fi
	@test -f "$(LIB_PATH)" || { echo "ERROR: missing $(LIB_PATH); run make build first" >&2; exit 1; }
	@test -x "$(PERSONALIZATIOND_BIN)" || { echo "ERROR: missing $(PERSONALIZATIOND_BIN); run make build first" >&2; exit 1; }
	install -d "$(DESTDIR)$(LIBDIR)"
	install -m 644 "$(LIB_PATH)" "$(DESTDIR)$(LIBDIR)/$(LIB_SONAME)"
	ln -sfn "$(LIB_SONAME)" "$(DESTDIR)$(LIBDIR)/$(LIB_NAME)"
	install -d "$(DESTDIR)$(AURI_INCLUDE_DIR)"
	install -m 644 "$(AURI_HEADER)" "$(DESTDIR)$(AURI_INCLUDE_DIR)/auri.h"
	install -D -m 755 "$(PERSONALIZATIOND_BIN)" \
		"$(DESTDIR)$(LIBEXEC)/auritype-personalizationd"
	install -D -m 644 packaging/systemd/auritype-personalization.service \
		"$(DESTDIR)$(SYSTEMD_USER_DIR)/auritype-personalization.service"
	install -D -m 644 packaging/systemd/auritype-personalization.socket \
		"$(DESTDIR)$(SYSTEMD_USER_DIR)/auritype-personalization.socket"
	install -D -m 644 data/config/config.toml \
		"$(DESTDIR)$(DATADIR)/config/config.toml"
	install -D -m 644 data/emoji/emoji.bin \
		"$(DESTDIR)$(DATADIR)/emoji/emoji.bin"
	install -D -m 644 data/symbol/symbol.bin \
		"$(DESTDIR)$(DATADIR)/symbol/symbol.bin"
	install -D -m 644 data/models/channel-cost-v1.txt \
		"$(DESTDIR)$(DATADIR)/models/channel-cost-v1.txt"
	@if [ -z "$(DESTDIR)" ]; then ldconfig; fi
	@if [ -z "$(DESTDIR)" ] && [ -n "$${SUDO_USER:-}" ] && command -v systemctl >/dev/null 2>&1; then \
		uid=$$(id -u "$$SUDO_USER"); \
		sudo -u "$$SUDO_USER" XDG_RUNTIME_DIR="/run/user/$$uid" \
			systemctl --user enable --now auritype-personalization.socket >/dev/null 2>&1 || true; \
	fi
	@echo "Installed libauri to $(DESTDIR)$(LIBDIR)/$(LIB_SONAME)"

reload: install
	ldconfig
	@echo "ldconfig refreshed; ldconfig -p | grep auri:"
	@ldconfig -p | grep -i auri || true

uninstall:
	rm -f "$(DESTDIR)$(LIBDIR)/$(LIB_SONAME)"
	rm -f "$(DESTDIR)$(LIBDIR)/$(LIB_NAME)"
	rm -f "$(DESTDIR)$(AURI_INCLUDE_DIR)/auri.h"
	rm -f "$(DESTDIR)$(LIBEXEC)/auritype-personalizationd"
	rm -f "$(DESTDIR)$(SYSTEMD_USER_DIR)/auritype-personalization.service"
	rm -f "$(DESTDIR)$(SYSTEMD_USER_DIR)/auritype-personalization.socket"
	rm -f "$(DESTDIR)$(DATADIR)/config/config.toml"
	rm -f "$(DESTDIR)$(DATADIR)/emoji/emoji.bin"
	rm -f "$(DESTDIR)$(DATADIR)/symbol/symbol.bin"
	rm -f "$(DESTDIR)$(DATADIR)/models/channel-cost-v1.txt"
	@if [ -z "$(DESTDIR)" ]; then ldconfig || true; fi
	@echo "Uninstalled"

clean:
	rm -rf "$(BUILD_ROOT)"
	find "$(CURDIR)/tools" -type d -name __pycache__ -prune -exec rm -rf {} +

# distclean：clean + 分发构建产物 dist/（deb/rpm/源码包）+ 拉取/生成的词库
# 产物（data/lexicons/<space> 全部为未入库文件），回到新鲜克隆状态；
# 不卸载已装到系统的文件（那是 uninstall 的职责）。
distclean: clean
	rm -rf "$(CURDIR)/dist"
	rm -rf "$(CURDIR)/data/lexicons/pinyin" "$(CURDIR)/data/lexicons/wubi86" "$(CURDIR)/data/lexicons/wubi98"

.PHONY: fetch fetch-lexicons debs verify-debs rpms verify-rpms vendored-tarball check-abi check-version
# One-shot asset fetch: real lexicons (shared cache) + all Cargo crates.
fetch: fetch-lexicons
	$(CARGO) fetch --locked --manifest-path "$(CARGO_MANIFEST)"

fetch-lexicons:
	bash "$(CURDIR)/scripts/fetch-lexicons.sh"

check-version:
	bash "$(CURDIR)/scripts/check-version.sh"

debs: check-version
	bash "$(CURDIR)/scripts/build-debs.sh" --profile="$(or $(PROFILE),release)"

verify-debs:
	bash "$(CURDIR)/scripts/verify-debs.sh"

rpms: check-version
	bash "$(CURDIR)/scripts/build-rpms.sh"

verify-rpms:
	bash "$(CURDIR)/scripts/verify-rpms.sh"

vendored-tarball:
	bash "$(CURDIR)/scripts/make-vendored-tarball.sh"

check-abi: build
	@ln -sf "$(LIB_NAME)" "$(CARGO_OUT_DIR)/$(LIB_SONAME)"
	cc -std=c11 -Wall -Wextra -Werror -I c-abi/include c-abi/tests/c_header_layout.c \
	  -L "$(CARGO_OUT_DIR)" -lauri -Wl,-rpath,"$(CARGO_OUT_DIR)" -o "$(BUILD_ROOT)/test_auri_c11"
	"$(BUILD_ROOT)/test_auri_c11"
	rm -f "$(BUILD_ROOT)/test_auri_c11" "$(CARGO_OUT_DIR)/$(LIB_SONAME)"

FORCE:
