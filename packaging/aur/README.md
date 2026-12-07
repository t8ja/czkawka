# Arch Linux / `yay` Packaging (`czkawka-t8ja-git`)

This directory contains an Arch Linux `PKGBUILD` and `.SRCINFO` for `czkawka-t8ja-git`, which builds and installs:

- `czkawka_cli` (`/usr/bin/czkawka_cli`) + bash, zsh, and fish completions
- `krokiet` (`/usr/bin/krokiet`) + `.desktop` launcher, SVG icon, and AppStream metainfo

## Install immediately (no AUR publishing required)

All build and runtime dependencies (`cargo`, `git`, `fontconfig`, `gcc-libs`, `glibc`, `hicolor-icon-theme`) are in the official Arch repositories, so `makepkg -si` handles dependency installation and pacman integration directly:

```bash
mkdir -p /tmp/czkawka-t8ja-git && cd /tmp/czkawka-t8ja-git
curl -fsSLO https://raw.githubusercontent.com/t8ja/czkawka/master/packaging/aur/PKGBUILD
makepkg -si
```

Or if you already cloned this repository locally:

```bash
cd packaging/aur
makepkg -si
```

Note: `yay -Bi .` fails on plain non-git directories (known `yay` bug where it runs `git reset` on the build directory). Use `makepkg -si` for local builds, or `yay -S czkawka-t8ja-git` if you publish it to the AUR below.

To also install optional `ffmpeg` support for Opus/WMA/APE/WavPack verification, lossless remux repair, and similar videos:

```bash
sudo pacman -S --needed ffmpeg
```

To rebuild and update later after new commits are pushed to `t8ja/czkawka`:

```bash
cd /tmp/czkawka-t8ja-git
makepkg -sif
```

## Optional: Publish to the AUR (for `yay -S czkawka-t8ja-git`)

Only do this if you want to maintain a separate fork package on `aur.archlinux.org`. If these changes are merged upstream into `qarmin/czkawka`, the upstream `czkawka-git` (and future `czkawka-cli` / `krokiet`) AUR packages will already include them.

1. Create an AUR account at https://aur.archlinux.org/register and add your SSH public key in your AUR profile.
2. Clone the new AUR package base (this initializes the empty repo on AUR):

```bash
git clone ssh://aur@aur.archlinux.org/czkawka-t8ja-git.git
cd czkawka-t8ja-git
```

3. Copy `PKGBUILD`, regenerate `.SRCINFO` with `makepkg`, verify a clean build, and push:

```bash
cp /path/to/czkawka/packaging/aur/PKGBUILD .
makepkg --printsrcinfo > .SRCINFO
git add PKGBUILD .SRCINFO
git commit -m "Initial upload: czkawka-t8ja-git"
git push -u origin master
```

After pushing, anyone on Arch Linux can install and update it with:

```bash
yay -S czkawka-t8ja-git
```

## Switching back to upstream packages later

Because `czkawka-t8ja-git` declares `provides=('czkawka' 'czkawka-cli' 'krokiet')` and `conflicts=(...)`, switching back to upstream once merged is a single command:

```bash
yay -S czkawka-git
# or stable releases:
yay -S czkawka-cli krokiet
```
