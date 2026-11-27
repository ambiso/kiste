{ pkgs, linux, windows }:

pkgs.runCommand "kiste-ci-artifacts" {
  nativeBuildInputs = [ pkgs.binutils pkgs.wine64Packages.minimal ];
} ''
  mkdir -p "$out/linux" "$out/windows"
  install -m755 ${linux}/bin/kiste "$out/linux/kiste"
  install -m755 ${windows}/bin/kiste.exe "$out/windows/kiste.exe"

  readelf -l "$out/linux/kiste" > linux-headers
  if grep -q INTERP linux-headers; then
    echo 'The Linux artifact requires a dynamic loader.' >&2
    exit 1
  fi
  objdump -p "$out/windows/kiste.exe" > windows-imports
  if grep -iqE 'DLL Name: *(libgcc|libstdc|libwinpthread)' windows-imports; then
    echo 'The Windows artifact requires a MinGW runtime DLL.' >&2
    exit 1
  fi

  "$out/linux/kiste" --version

  export HOME="$TMPDIR/home"
  export WINEPREFIX="$HOME/.wine" WINEARCH=win64 WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml="
  mkdir -p "$HOME"
  wineboot --init
  # The Z: drive maps the Unix root into Wine as a reparse point.
  mkdir -p "$WINEPREFIX/drive_c/project/assets" "$WINEPREFIX/drive_c/store"
  (
    cd "$WINEPREFIX/drive_c/project"
    kiste() { wine "$out/windows/kiste.exe" --quiet --project 'C:\project' "$@"; }
    printf 'ci smoke test\n' > assets/test.txt
    kiste init local 'C:\store'
    kiste add assets
    kiste push
    mv assets/test.txt expected
    kiste sync --restore-missing
    cmp expected assets/test.txt
  )
  echo 'Windows local-store smoke test passed.'

  for platform in linux windows; do
    install -m644 ${../LICENSE} "$out/$platform/LICENSE"
  done
  (cd "$out/linux" && sha256sum kiste > SHA256SUMS)
  (cd "$out/windows" && sha256sum kiste.exe > SHA256SUMS)
''
