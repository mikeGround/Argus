Unofficial Linux version of [Argus](https://github.com/Ray-lea/Argus). The upstream project neither publishes nor supports it: report problems with this version in this repository.

This is a pre-release. The main targets are AnduinOS 2.1.1 (GNOME) and CachyOS (KDE Plasma); some hardware and desktops are not verified yet, see [known limitations](@TREE@/docs-en/guide/linux.md#known-limitations).

### Run it

Needs x86-64, glibc 2.39 or later (Ubuntu 24.04 and distributions of the same age), systemd, and a graphics driver with Vulkan or OpenGL.

1. Download the `.AppImage` file and its `.sha256` file into the same folder.
2. Check the download: `sha256sum --check Argus_*.AppImage.sha256`
3. Make it executable and start it: `chmod +x Argus_*.AppImage`, then open the file.

Argus doesn't update itself on Linux; download new versions here.

### What differs from Windows

The taskbar monitor, always on top, kernel sensors (PawnIO), efficiency mode, digital signatures and some other features aren't available on Linux. The [Linux guide](@TREE@/docs-en/guide/linux.md#removed-features) lists them all, with the reasons and alternatives.

For what is new in this version, see the [changelog](@TREE@/changelog/en-US.md). It is written for Windows, so not every entry applies to Linux.

---

### Po polsku

Nieoficjalna, wstępna wersja [Argusa](https://github.com/Ray-lea/Argus) dla Linuksa. Projekt źródłowy jej nie wydaje ani nie wspiera, więc problemy zgłaszaj w tym repozytorium.

Wymaga systemu x86-64 z glibc 2.39 lub nowszym (np. Ubuntu 24.04), systemd oraz sterownika graficznego z Vulkanem lub OpenGL. Pobierz plik `.AppImage`, nadaj mu prawo wykonywania (`chmod +x`) i uruchom. Argus na Linuksie nie aktualizuje się sam.

Niektórych funkcji, takich jak monitor paska zadań czy czujniki jądra, na Linuksie nie ma. Zobacz [pełną listę](@TREE@/docs-en/guide/linux.md#removed-features) (po angielsku) i [historię zmian](@TREE@/changelog/pl-PL.md).
