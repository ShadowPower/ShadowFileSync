PREFIX ?= $(HOME)/.local
root = $(DESTDIR)$(PREFIX)
app = io.shadowfilesync.ShadowFileSync
desktop = $(root)/share/applications/$(app).desktop
metainfo = $(root)/share/metainfo/$(app).metainfo.xml
icon = $(root)/share/icons/hicolor/scalable/apps/$(app).svg
mime = $(root)/share/mime/packages/$(app).xml
licensedir = $(root)/share/licenses/shadowfilesync

.PHONY: install uninstall
install:
	install -Dm755 shadowfilesync "$(root)/bin/shadowfilesync"
	install -Dm644 $(app).desktop "$(desktop)"
	install -Dm644 $(app).metainfo.xml "$(metainfo)"
	install -Dm644 $(app).xml "$(mime)"
	install -Dm644 shadowfilesync.svg "$(icon)"
	install -Dm644 LICENSE-MIT "$(licensedir)/LICENSE-MIT"
	install -Dm644 LICENSE-APACHE "$(licensedir)/LICENSE-APACHE"
	install -Dm644 LICENSE-LUCIDE "$(licensedir)/LICENSE-LUCIDE"
	$(refresh)

uninstall:
	rm -f "$(root)/bin/shadowfilesync" "$(desktop)" "$(metainfo)" "$(mime)" "$(icon)" \
	      "$(licensedir)/LICENSE-MIT" "$(licensedir)/LICENSE-APACHE" "$(licensedir)/LICENSE-LUCIDE"
	rmdir --ignore-fail-on-non-empty "$(licensedir)" 2>/dev/null || true
	$(refresh)

define refresh
	@if test -z "$(DESTDIR)"; then \
	  if command -v update-mime-database >/dev/null; then update-mime-database "$(root)/share/mime"; fi; \
	  if command -v update-desktop-database >/dev/null; then update-desktop-database "$(root)/share/applications"; fi; \
	  if command -v gtk-update-icon-cache >/dev/null; then gtk-update-icon-cache -f -t "$(root)/share/icons/hicolor" 2>/dev/null || true; fi; \
	fi
endef
