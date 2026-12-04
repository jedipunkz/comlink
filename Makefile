# Android release signing (android/README.md, "Release key").
#
#   make android-release-secrets   create the signing key once, store it in the repository secrets
#   make android-release           build and publish the APK now (.github/workflows/release.yml)
#
# Keep $(RELEASE_DIR) backed up: APKs signed with another key do not install
# over existing ones.

RELEASE_DIR ?= $(HOME)/.config/comlink-release
REPO ?= jedipunkz/comlink
# Homebrew's JDK first: /usr/bin/keytool on macOS is a stub without a JDK.
KEYTOOL ?= $(firstword $(wildcard /opt/homebrew/opt/openjdk@21/bin/keytool) keytool)

.PHONY: android-release-secrets android-release

android-release-secrets: $(RELEASE_DIR)/release.p12
	base64 < $< | gh secret set ANDROID_KEYSTORE_BASE64 -R $(REPO)
	gh secret set ANDROID_KEYSTORE_PASSWORD -R $(REPO) < $(RELEASE_DIR)/password
	gh secret list -R $(REPO)

android-release:
	gh workflow run release.yml -R $(REPO)

$(RELEASE_DIR)/password:
	@if [ -e $(RELEASE_DIR)/release.p12 ]; then \
		echo "$(RELEASE_DIR)/release.p12 exists without its password; not creating a new one" >&2; exit 1; fi
	mkdir -p -m 700 $(@D)
	umask 077 && openssl rand -hex 24 > $@

# Order-only: a newer password file must not replace an existing key.
$(RELEASE_DIR)/release.p12: | $(RELEASE_DIR)/password
	umask 077 && $(KEYTOOL) -genkeypair -keystore $@ -storetype PKCS12 -alias comlink \
		-keyalg RSA -keysize 4096 -validity 10000 -dname CN=comlink \
		-storepass "$$(cat $(RELEASE_DIR)/password)" -keypass "$$(cat $(RELEASE_DIR)/password)"
