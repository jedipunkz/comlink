# Server install of comlink-agent.
#
#   make build       cargo build --release
#   make install     build, then copy comlink-agent to $(PREFIX)
#   make reinstall   install, then stop the running daemon so that the new
#                    binary takes over (sessions are saved and come back on
#                    the next connection; their programs are restarted)

PREFIX ?= $(HOME)/.bin
BIN := comlink-agent

.PHONY: build install reinstall

build:
	cargo build --release --locked -p $(BIN)

# Copy, then rename: a running binary cannot be overwritten ("Text file
# busy"), but it can be replaced.
install: build
	mkdir -p $(PREFIX)
	install -m 755 target/release/$(BIN) $(PREFIX)/$(BIN).new
	mv -f $(PREFIX)/$(BIN).new $(PREFIX)/$(BIN)

# "[c]" keeps pkill from matching this recipe's own shell.
reinstall: install
	@if pkill -f '[c]omlink-agent daemon'; then echo "stopped the running daemon"; else echo "no daemon running"; fi
