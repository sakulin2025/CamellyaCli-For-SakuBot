CARGO ?= cargo
PREFIX ?= $(HOME)/.local
PACKAGE_NAME := camellya-cli
BIN_PATH := $(PREFIX)/bin/camellya

.PHONY: help build release test fmt clippy check install uninstall clean

help:
	@echo "可用目标："
	@echo "  make build     编译调试版本"
	@echo "  make release   编译发布版本"
	@echo "  make install   安装到 $(BIN_PATH)"
	@echo "  make uninstall 卸载 $(PACKAGE_NAME)"
	@echo "  make test      运行测试"
	@echo "  make fmt       格式化代码"
	@echo "  make clippy    运行 Clippy 检查"
	@echo "  make check     运行 fmt 检查、Clippy 和测试"
	@echo "  make clean     清理编译产物"

build:
	$(CARGO) build --locked

release:
	$(CARGO) build --release --locked

test:
	$(CARGO) test --locked

fmt:
	$(CARGO) fmt

clippy:
	$(CARGO) clippy --all-targets --locked -- -D warnings

check:
	$(CARGO) fmt --check
	$(CARGO) clippy --all-targets --locked -- -D warnings
	$(CARGO) test --locked

install:
	$(CARGO) install --path . --locked --force --root "$(PREFIX)"

uninstall:
	$(CARGO) uninstall --root "$(PREFIX)" $(PACKAGE_NAME)

clean:
	$(CARGO) clean
