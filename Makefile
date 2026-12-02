SHELL := /bin/bash
.SHELLFLAGS := -eu -o pipefail -c

# ---------------------------------------------------------------------------
# 安装路径（本地调试）
# ---------------------------------------------------------------------------
PREFIX        ?= /usr

# 自动获取 Debian/Ubuntu 的 Multiarch 目录名
DEB_HOST_MULTIARCH ?= $(shell dpkg-architecture -qDEB_HOST_MULTIARCH 2>/dev/null)

ifneq ($(DEB_HOST_MULTIARCH),)
    LIBDIR    ?= $(PREFIX)/lib/$(DEB_HOST_MULTIARCH)
else
    LIBDIR    ?= $(PREFIX)/lib
endif

# ---------------------------------------------------------------------------
# Rust 构建参数
# ---------------------------------------------------------------------------
LIB_NAME      := libauri.so
LIB_SONAME    := libauri.so.1

RUNTIME_DIR   := .
CARGO_MANIFEST := $(RUNTIME_DIR)/Cargo.toml

BUILD_ROOT    := $(CURDIR)/target
ARCH_DIR      := $(if $(DEB_HOST_MULTIARCH),$(DEB_HOST_MULTIARCH),$(shell uname -m)-linux-gnu)
CARGO_TARGET_DIR ?= $(BUILD_ROOT)/$(ARCH_DIR)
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

.DEFAULT_GOAL := build
.DELETE_ON_ERROR:

.PHONY: help build check test test-fast lexicon-dev lexicon-dev-pinyin lexicon-dev-wubi lexicon-build-pinyin lexicon-audit lexicon-build-wubi gate-lexicon install uninstall reload clean distclean check-soname cloud-helper check-no-cloud FORCE

help:
	@echo "Usage: make [target]"
	@echo ""
	@echo "Targets:"
	@echo "  build         Compile $(LIB_NAME) (release, with debuginfo)"
	@echo "  check         Fast syntax & type checking without linking (cargo check)"
	@echo "  test          Full gate: workspace + auri/auri-decoder (real lexicons, serial tail)"
	@echo "  test-fast     Smoke gate: same commands with AURI_LEXICON_ROOT= (no lexicon loads)"
	@echo "  lexicon-build-pinyin  Wipe OUT/pinyin and write generation 1"
	@echo "                vars: INPUT=<dir of *.dict.yaml> [OUT=<root>]"
	@echo "                default OUT=data/lexicons"
	@echo "  lexicon-build-wubi  Wipe OUT/wubi86 and OUT/wubi98, then write generation 1"
	@echo "                vars: INPUT=<dir of wubi yaml + charset/> [OUT=<root>]"
	@echo "                default OUT=data/lexicons"
	@echo "  lexicon-audit Verify + audit OUT/pinyin (SHA-256, code order, readings)"
	@echo "  gate-lexicon  Full release gate on OUT (scripts/gate-lexicon.sh)"
	@echo "  install       Install .so + soname symlink + header to \$$PREFIX（**开发路径**，保留调试符号；发布请用 deb）"
	@echo "  uninstall     Remove files installed by 'make install'（不随 clean/distclean）"
	@echo "  reload        Reinstall and refresh ldconfig cache"
	@echo "  check-soname  Verify DT_SONAME of built library"
	@echo "  cloud-helper  Build optional auritype-cloud-helper (package auri-cloud-helper, ADR-0019)"
	@echo "  check-no-cloud Gate: libauri has no cloud/network/secret-service deps (ADR-0019)"
	@echo "  clean         Remove cargo build dir（runtime/target only）"
	@echo "  distclean     同 clean（无 configure 产物；不卸载）"
	@echo ""
	@echo "仓库级 clean/产物：make -C .. clean|distclean|debs|verify-debs"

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
# - unset CARGO_TARGET_DIR/CARGO_HOME：复用普通 cargo test 的 ./target 与
#   ~/.cargo 缓存（仅测试目标如此，避免为测试另建一套编译树）。
test:
	unset CARGO_TARGET_DIR CARGO_HOME; $(CARGO) test --workspace --exclude auri --exclude auri-decoder
	unset CARGO_TARGET_DIR CARGO_HOME; $(CARGO) test -p auri -p auri-decoder -- --test-threads=1

test-fast:
	unset CARGO_TARGET_DIR CARGO_HOME; AURI_LEXICON_ROOT= $(CARGO) test --workspace --exclude auri --exclude auri-decoder
	unset CARGO_TARGET_DIR CARGO_HOME; AURI_LEXICON_ROOT= $(CARGO) test -p auri -p auri-decoder -- --test-threads=1

# ---------------------------------------------------------------------------
# 词库构建（AURILEX 单段）
# ---------------------------------------------------------------------------
# 发布根 `<OUT>/<码空间>/{manifest.json, segments/base-1.alx}`。
# 14 个语料文件合成一个拼音段（带声调/异读）。build 目标先删码空间，再写第 1 代。
#   make lexicon-build-pinyin INPUT=<repo>/data/wanxiang/dicts [OUT=<root>]
#   make lexicon-build-wubi INPUT=<repo>/data/wubi [OUT=<root>]
# 两个 build 目标默认 OUT=data/lexicons，先删对应码空间再写第 1 代。
# 命令行 OUT= 改写到别的发布根，同样先删该根下的码空间。
# 之后可用 `make gate-lexicon OUT=...`（或 scripts/gate-lexicon.sh）跑完整发布门禁。
# 产品语料不在 libauri 树内。未传 INPUT 时用仓内夹具目录（可为空，目标会失败并提示）。
# 拼音与五笔各用自己的 INPUT：一个目录只服务正在跑的那个目标。
INPUT   ?= $(CURDIR)/data/fixtures/dicts
OUT     ?= ../dist/lexicon
# 排除项：非拼音码（简拼/T9）、中英混输、错音表、方言 —— 与规范 §7 的纳入清单互补
EXCLUDE ?= abbrev,t9_abbrev,mixed,cuoyin,fangyan
# lexicon-* 配方 unset 掉 multiarch CARGO_TARGET_DIR，cargo 写入 $(BUILD_ROOT)/release。
CONVERT_BIN := $(BUILD_ROOT)/release/auritype-convert
DEV_LEXICON := $(CURDIR)/data/lexicons

# 产品仓脚本。旧检出 libauri 在 runtime/（../scripts）；submodule 在 deps/libauri（../../scripts）。
ifneq ($(wildcard $(CURDIR)/../scripts/gate-lexicon.sh),)
PRODUCT_SCRIPTS := $(CURDIR)/../scripts
else
PRODUCT_SCRIPTS := $(CURDIR)/../../scripts
endif

# 五笔语料目录就是 INPUT（与拼音同一变量、各跑各的目录）。
# 需要：wubi86.chars.dict.yaml、wubi86.words.dict.yaml、wubi98.dict.yaml、charset/GB18030-27533.txt
WUBI_86_CHARS := $(INPUT)/wubi86.chars.dict.yaml
WUBI_86_WORDS := $(INPUT)/wubi86.words.dict.yaml
WUBI_98       := $(INPUT)/wubi98.dict.yaml
WUBI_COMMON   := $(INPUT)/charset/GB18030-27533.txt

define convert_wubi
	CARGO_TARGET_DIR=$(BUILD_ROOT) $(CARGO) build --release -p auritype-lexical-convert
	$(CONVERT_BIN) --code-space wubi86 --input $(WUBI_86_CHARS) --input $(WUBI_86_WORDS) \
	    --output $(1)/wubi86 --report-json $(CURDIR)/target/wubi86-report.json
	$(CONVERT_BIN) --code-space wubi98 --input $(WUBI_98) \
	    --common-charset $(WUBI_COMMON) --freq-source $(WUBI_86_CHARS) \
	    --output $(1)/wubi98 --report-json $(CURDIR)/target/wubi98-report.json
	cp $(CURDIR)/data/lexicons/licenses/wubi86-GPL-3.0 $(1)/wubi86/LICENSE
	cp $(CURDIR)/data/lexicons/licenses/wubi86-README.md $(1)/wubi86/README.md
	cp $(CURDIR)/data/lexicons/licenses/wubi98-UNLICENSE $(1)/wubi98/LICENSE
	cp $(CURDIR)/data/lexicons/licenses/wubi98-README.md $(1)/wubi98/README.md
	CARGO_TARGET_DIR=$(BUILD_ROOT) $(CARGO) run --release -p auri-lexical --example audit_table -- $(1)/wubi86 $(1)/wubi98
endef

define convert_lexicon
	CARGO_TARGET_DIR=$(BUILD_ROOT) $(CARGO) build --release -p auritype-lexical-convert
	$(CONVERT_BIN) --input-dir $(INPUT) --output $(1)/pinyin \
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
	@test -n "$$(ls $(INPUT)/*.dict.yaml 2>/dev/null | head -1)" || { \
	  echo "ERROR: INPUT=$(INPUT) has no *.dict.yaml" >&2; \
	  echo "       make lexicon-build-pinyin INPUT=<repo>/data/wanxiang/dicts [OUT=<root>]" >&2; \
	  exit 2; \
	}
	rm -rf "$(OUT)/pinyin"
	$(call convert_lexicon,$(OUT))

lexicon-build-wubi:
	@test -n "$(OUT)" || { echo "ERROR: OUT is empty" >&2; exit 2; }
	@test -f "$(WUBI_86_CHARS)" && test -f "$(WUBI_86_WORDS)" \
	  && test -f "$(WUBI_98)" && test -f "$(WUBI_COMMON)" || { \
	  echo "ERROR: INPUT=$(INPUT) is missing Wubi sources" >&2; \
	  echo "       need wubi86.chars.dict.yaml, wubi86.words.dict.yaml, wubi98.dict.yaml, charset/GB18030-27533.txt" >&2; \
	  echo "       make lexicon-build-wubi INPUT=<repo>/data/wubi [OUT=<root>]" >&2; \
	  exit 2; \
	}
	rm -rf "$(OUT)/wubi86" "$(OUT)/wubi98"
	$(call convert_wubi,$(OUT))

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
	install -d "$(DESTDIR)$(LIBDIR)"
	install -m 644 "$(LIB_PATH)" "$(DESTDIR)$(LIBDIR)/$(LIB_SONAME)"
	ln -sf "$(LIB_SONAME)" "$(DESTDIR)$(LIBDIR)/$(LIB_NAME)"
	install -d "$(DESTDIR)$(AURI_INCLUDE_DIR)"
	install -m 644 "$(AURI_HEADER)" "$(DESTDIR)$(AURI_INCLUDE_DIR)/auri.h"
	install -D -m 755 "$(PERSONALIZATIOND_BIN)" \
		"$(DESTDIR)/usr/libexec/auritype-personalizationd"
	install -D -m 644 \
		$(PRODUCT_SCRIPTS)/../bridge/data/systemd/user/auritype-personalization.service \
		"$(DESTDIR)/usr/lib/systemd/user/auritype-personalization.service"
	install -D -m 644 data/emoji/emoji.bin \
		"$(DESTDIR)/usr/share/auritype/emoji/emoji.bin"
	install -D -m 644 data/symbol/symbol.bin \
		"$(DESTDIR)/usr/share/auritype/symbol/symbol.bin"
	@echo "Installed to $(DESTDIR)$(LIBDIR)/$(LIB_SONAME)"

reload: install
	ldconfig
	@echo "ldconfig refreshed; ldconfig -p | grep auri:"
	@ldconfig -p | grep -i auri || true

uninstall:
	rm -f "$(DESTDIR)$(LIBDIR)/$(LIB_SONAME)"
	rm -f "$(DESTDIR)$(LIBDIR)/$(LIB_NAME)"
	rm -f "$(DESTDIR)$(AURI_INCLUDE_DIR)/auri.h"
	rm -f "$(DESTDIR)/usr/libexec/auritype-personalizationd"
	rm -f "$(DESTDIR)/usr/lib/systemd/user/auritype-personalization.service"
	rm -f "$(DESTDIR)/usr/share/auritype/emoji/emoji.bin"
	rm -f "$(DESTDIR)/usr/share/auritype/symbol/symbol.bin"
	@echo "Uninstalled"

clean:
	rm -rf "$(BUILD_ROOT)"

# 与 GNU 惯例一致：distclean 不承担 uninstall。
distclean: clean

# ---------------------------------------------------------------------------
# V8 M2–M6：里程碑 --quick 仍可用；需夹具的 *-check 已退役（夹具已清盘）。
# 段级回归请用下方 m7-*（共用 $(DEV_LEXICON)）。
# ---------------------------------------------------------------------------
.PHONY: m2-quick m3-quick m4-quick m5-quick m6-quick
m2-quick:
	../scripts/v8-m2-check.sh --quick
m3-quick:
	../scripts/v8-m3-check.sh --quick
m4-quick:
	../scripts/v8-m4-check.sh --quick
m5-quick:
	../scripts/v8-m5-check.sh --quick
m6-quick:
	../scripts/v8-m6-check.sh --quick

# V8 M7 回归门禁（共用 runtime/data/lexicons，不另建词库）
# 见 docs/governance/rfc/v8-m7-release.md；清扫：make m7-clean
.PHONY: m7-quick m7-gate m7-ci4 m7-clean
m7-quick:
	../scripts/v8-m7-gate.sh --quick

m7-gate:
	../scripts/v8-m7-gate.sh --ci4 --lexicon-root $(DEV_LEXICON)

m7-ci4:
	../scripts/v8-m7-ci4-build.sh

m7-clean:
	../scripts/v8-m7-clean.sh

.PHONY: fetch-lexicons debs verify-debs vendored-tarball check-abi
fetch-lexicons:
	bash "$(CURDIR)/scripts/fetch-lexicons.sh"

debs:
	bash "$(CURDIR)/scripts/build-debs.sh" --profile="$(or $(PROFILE),release)"

verify-debs:
	bash "$(CURDIR)/scripts/verify-debs.sh"

vendored-tarball:
	bash "$(CURDIR)/scripts/make-vendored-tarball.sh"

check-abi: build
	@ln -sf "$(LIB_NAME)" "$(CARGO_OUT_DIR)/$(LIB_SONAME)"
	cc -std=c11 -Wall -Wextra -Werror -I c-abi/include c-abi/tests/c_header_layout.c \
	  -L "$(CARGO_OUT_DIR)" -lauri -Wl,-rpath,"$(CARGO_OUT_DIR)" -o "$(BUILD_ROOT)/test_auri_c11"
	"$(BUILD_ROOT)/test_auri_c11"
	rm -f "$(BUILD_ROOT)/test_auri_c11" "$(CARGO_OUT_DIR)/$(LIB_SONAME)"

FORCE:
