#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Makes two real drives on a CI runner, one with exFAT and one with FAT32, and
# puts their folders into STICK_EXFAT and STICK_FAT32 for the next steps.
set -euo pipefail

for kind in exfat fat32; do
  image="$RUNNER_TEMP/$kind"
  case "$RUNNER_OS" in
    macOS)
      stick="$RUNNER_TEMP/stick-$kind"
      if [ $kind = exfat ]; then fs='ExFAT'; else fs='MS-DOS FAT32'; fi
      hdiutil create -size 128m -layout MBRSPUD -fs "$fs" -volname STICK "$image.dmg"
      hdiutil attach "$image.dmg" -nobrowse -mountpoint "$stick"
      found=$(diskutil info "$stick" | sed -n 's/^ *File System Personality: *//p')
      wanted=$fs
      ;;
    Linux)
      stick="$RUNNER_TEMP/stick-$kind"
      mkdir "$stick"
      truncate -s 128M "$image.img"
      own="loop,uid=$(id -u),gid=$(id -g)"
      if [ $kind = exfat ]; then
        sudo apt-get update -q
        sudo apt-get install -yq exfatprogs
        sudo modprobe exfat || {
          sudo apt-get install -yq "linux-modules-extra-$(uname -r)"
          sudo modprobe exfat
        }
        mkfs.exfat "$image.img"
        sudo mount -t exfat -o "$own" "$image.img" "$stick"
        wanted=exfat
      else
        mkfs.vfat -F 32 "$image.img"
        sudo mount -t vfat -o "$own,utf8=1" "$image.img" "$stick"
        wanted=vfat
      fi
      found=$(findmnt -n -o FSTYPE "$stick")
      ;;
    Windows)
      if [ $kind = exfat ]; then letter=U; else letter=V; fi
      stick="$letter:/"
      # diskpart wants one kind of slashes.
      image=$(cygpath -w "$image")
      printf '%s\r\n' "create vdisk file=\"$image.vhd\" maximum=128 type=fixed" 'attach vdisk' \
        'create partition primary' "format fs=$kind quick" "assign letter=$letter" > "$image.txt"
      MSYS_NO_PATHCONV=1 diskpart /s "$image.txt"
      found=$(powershell -NoProfile -Command "(Get-Volume -DriveLetter $letter).FileSystem" | tr -d '\r')
      wanted=$kind
      ;;
  esac
  echo "$stick has $found"
  if [ "$(tr '[:upper:]' '[:lower:]' <<< "$found")" != "$(tr '[:upper:]' '[:lower:]' <<< "$wanted")" ]; then
    echo "::error::$stick has '$found' and not '$wanted'"
    exit 1
  fi
  echo "STICK_$(tr '[:lower:]' '[:upper:]' <<< "$kind")=$stick" >> "$GITHUB_ENV"
done
