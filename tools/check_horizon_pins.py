#!/usr/bin/env python3
"""Enforce the single Horizon / horizon-mixins / 26.3 resource pins.

The JSON file is the source of truth. CI, the client manifest, xtask, and the
real-Horizon checks all repeat these values; this script fails if any copy
drifts or if a checkout step stops using the workflow env variables.
"""
import hashlib
import json
import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PINS = json.loads((ROOT / "tools/horizon-revisions.json").read_text(encoding="utf-8"))
errors: list[str] = []


def check(what: str, actual: str, expected: str) -> None:
    if actual != expected:
        errors.append(f"{what}: {actual!r} != {expected!r}")


native = json.loads((ROOT / "mod/litospherity/horizon-native.json").read_text(encoding="utf-8"))
check("horizon-native.json game", native["game"], PINS["game"])
check("horizon-native.json horizon", native["horizon"], PINS["horizon"])
check("horizon-native.json mixins", native["mixins"], PINS["horizon_mixins"])

client = tomllib.loads(
    (ROOT / "mod/litospherity/mixins/litospherity/horizon-mixin.toml").read_text(encoding="utf-8")
)
check(
    "client horizon_revision",
    client["compatibility"]["horizon_revision"],
    PINS["horizon"],
)

xtask = (ROOT / "tools/xtask/src/main.rs").read_text(encoding="utf-8")
match = re.search(r'const HORIZON_REV: &str = "([0-9a-f]{40})";', xtask)
if not match:
    errors.append("xtask: РЅРµ РЅР°Р№РґРµРЅ const HORIZON_REV")
else:
    check("xtask HORIZON_REV", match.group(1), PINS["horizon"])

ci = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
for key, pin in (
    ("HORIZON_REV", PINS["horizon"]),
    ("HORIZON_MIXINS_REV", PINS["horizon_mixins"]),
    ("MCMETA_REV", PINS["mcmeta"]),
    ("LIBM_TAG", PINS["libm_tag"]),
):
    match = re.search(rf"^\s*{key}:\s*['\"]?([^'\"\s#]+)['\"]?\s*$", ci, re.M)
    if not match:
        errors.append(f"ci.yml: РЅРµС‚ env.{key}")
    else:
        check(f"ci.yml env.{key}", match.group(1), pin)

# Every external checkout must use the env expression, never a second literal.
repository = None
for raw in ci.splitlines():
    line = raw.strip()
    if line.startswith("repository:"):
        repository = line.split(":", 1)[1].strip().strip("'\"")
    elif line.startswith("ref:"):
        ref = line.split(":", 1)[1].strip().strip("'\"")
        expected = {
            "horizon-rust/horizon": "${{ env.HORIZON_REV }}",
            "horizon-rust/horizon-mixins": "${{ env.HORIZON_MIXINS_REV }}",
            "misode/mcmeta": "${{ env.MCMETA_REV }}",
            "rust-lang/compiler-builtins": "${{ env.LIBM_TAG }}",
        }.get(repository or "")
        if expected is None:
            errors.append(f"ci.yml: ref {ref!r} Сѓ РЅРµРёР·РІРµСЃС‚РЅРѕРіРѕ repository={repository!r}")
        else:
            check(f"ci.yml checkout {repository} ref", ref, expected)

for stale in (
    "f319701e8c9ab657ff562250b3ba07b2d654e3bc",
    "0d6b103c70633d8fd9443d8d0acd3aadaacedb06",
    "e8cd0aa38cffef49cb2e088ef716baa107148c02",
):
    if stale in ci or stale in xtask or stale in json.dumps(native):
        errors.append(f"РѕСЃС‚Р°Р»РѕСЃСЊ СЃС‚Р°СЂРѕРµ Р·Р°РєСЂРµРїР»РµРЅРёРµ {stale}")

run_sh = (ROOT / "tools/horizon-core-check/run.sh").read_text(encoding="utf-8")
if "horizon-revisions.json" not in run_sh:
    errors.append("horizon-core-check/run.sh РЅРµ С‡РёС‚Р°РµС‚ РµРґРёРЅС‹Р№ С„Р°Р№Р» Р·Р°РєСЂРµРїР»РµРЅРёР№")
package = (ROOT / "tools/package_mod.py").read_text(encoding="utf-8")
if "horizon-revisions.json" not in package:
    errors.append("package_mod.py РЅРµ С‡РёС‚Р°РµС‚ РµРґРёРЅС‹Р№ С„Р°Р№Р» Р·Р°РєСЂРµРїР»РµРЅРёР№")

# New .hmod pins (docs/PLAN-HORIZON-PORT.md)
for key in ("hmod_game", "hmod_horizon", "hmod_mixins", "hmod_sdk", "hmod_rust"):
    if key not in PINS or not PINS[key]:
        errors.append(f"horizon-revisions.json: РЅРµС‚ РєР»СЋС‡Р° {key}")

hmod_manifest_path = ROOT / "hmod/horizon-mod.toml"
if hmod_manifest_path.is_file():
    hmod_manifest = tomllib.loads(hmod_manifest_path.read_text(encoding="utf-8"))
    hmod_native = hmod_manifest.get("native", {})
    if "hmod_game" in PINS:
        check("hmod/horizon-mod.toml [native] game", hmod_native.get("game", ""), PINS["hmod_game"])
    if "hmod_horizon" in PINS:
        check("hmod/horizon-mod.toml [native] horizon", hmod_native.get("horizon", ""), PINS["hmod_horizon"])
    if "hmod_mixins" in PINS:
        check("hmod/horizon-mod.toml [native] mixins", hmod_native.get("mixins", ""), PINS["hmod_mixins"])
else:
    errors.append("РЅРµС‚ hmod/horizon-mod.toml")


def collect_core_hashes(base: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    cargo = base / "Cargo.toml"
    if cargo.is_file():
        out["Cargo.toml"] = hashlib.sha256(cargo.read_bytes()).hexdigest()
    src = base / "src"
    if src.is_dir():
        for p in sorted(src.rglob("*")):
            if p.is_file():
                rel = p.relative_to(base).as_posix()
                out[rel] = hashlib.sha256(p.read_bytes()).hexdigest()
    return out


hmod_core = ROOT / "hmod/src/litho_core"
if hmod_core.is_dir():
    expected_core = collect_core_hashes(ROOT / "crates/litho-core")
    actual_core = collect_core_hashes(hmod_core)
    if actual_core != expected_core:
        missing = sorted(set(expected_core) - set(actual_core))
        extra = sorted(set(actual_core) - set(expected_core))
        changed = sorted(
            k for k in set(expected_core) & set(actual_core) if expected_core[k] != actual_core[k]
        )
        errors.append(
            f"hmod/src/litho_core РЅРµ СЃРѕРІРїР°РґР°РµС‚ СЃ crates/litho-core "
            f"(missing={missing}, extra={extra}, changed={changed})"
        )

if errors:
    for error in errors:
        print(f"PIN ERROR: {error}", file=sys.stderr)
    raise SystemExit(1)
print(
    "Horizon pins OK: "
    f"legacy={PINS['game']}/{PINS['horizon'][:7]} "
    f"hmod={PINS['hmod_game']}/{PINS['hmod_horizon'][:7]}/{PINS['hmod_mixins'][:7]}"
)

