#!/usr/bin/env python3
"""Г3 (docs/PLAN-HORIZON-PORT.md): generate Horizon .hmod data/ and assets/ from vanilla 26.3 server.jar.

    python3 tools/hmod_resources.py <server.jar 26.3> <out_dir> [--version v1-dev-w]

Rules enforced here (see docs/HORIZON-SDK-NOTES.md):
- Horizon mounts every enabled mod's `data/` into ALL worlds (including existing
  vanilla worlds). Therefore we MUST NOT override any `minecraft:overworld/*`
  density_function, noise_settings, or dimension_type.
- All 15 affected overworld density nodes are emitted under
  `data/litospherity/worldgen/density_function/<mode>/*.json` with internal
  references rewritten from `minecraft:overworld/<X>` to `litospherity:<mode>/<X>`,
  while caves and ore veins continue referencing vanilla `minecraft:overworld/caves/*`.
- Each `litospherity:field` and `litospherity:lava_aquifer` node explicitly carries
  `"mode"` and `"version"` (default `"v1-dev-w"`), matching `hmod/src/density.rs`.
- Mojang JSON files are never committed to git; they are read from `server.jar`
  at staging/packaging time.
"""
import argparse
import json
import shutil
from pathlib import Path

from fabric_resources import vanilla, write

# 8 Litospherity column fields exposed as cached density functions.
FIELD_DF_MAP = {
    "continents": "continents",
    "erosion": "erosion",
    "ridges": "ridges",
    "ridges_folded": "pv",
    "temperature": "temperature",
    "vegetation": "vegetation",
    "offset": "offset",
    "factor": "factor",
}

# 6 vanilla overworld density functions that transitively depend on the 8 fields
# or on `base_3d_noise` (verified against 26.3.jar in Г1).
DERIVED_VANILLA_DFS = (
    "depth",
    "jaggedness",
    "preliminary_surface_level",
    "chunk_surface_level",
    "sloped_cheese",
    "final_density",
)

# All 15 namespaced nodes owned by `litospherity:<mode>/*`.
OWNED_DF_NAMES = frozenset(FIELD_DF_MAP) | frozenset(DERIVED_VANILLA_DFS) | {"base_3d_noise"}

MODES = ("gameplay", "scientific")


def field_node(field_name: str, mode: str, version: str) -> dict:
    return {
        "type": "minecraft:cache",
        "input": {
            "type": "litospherity:field",
            "field": field_name,
            "mode": mode,
            "version": version,
        },
    }


def rewrite_overworld_refs(node, mode: str):
    """Rewrite references to any of our 15 owned nodes to `litospherity:<mode>/<name>`."""
    if isinstance(node, str):
        prefix = "minecraft:overworld/"
        if node.startswith(prefix):
            tail = node[len(prefix):]
            if tail in OWNED_DF_NAMES:
                return f"litospherity:{mode}/{tail}"
        return node
    if isinstance(node, dict):
        return {k: rewrite_overworld_refs(v, mode) for k, v in node.items()}
    if isinstance(node, list):
        return [rewrite_overworld_refs(v, mode) for v in node]
    return node


def calm_surface_density_for_mode(original, mode: str, version: str) -> dict:
    """Restore the core surface after 4x4x8 interpolation inside calm corridors.

    Matches `fabric_resources.calm_surface_density` algebraically while tagging
    each `litospherity:field` node with explicit `mode` and `version`.
    """
    def field(name: str) -> dict:
        return field_node(name, mode, version)

    def choose(x, lo, hi, inside, outside):
        return {
            "type": "minecraft:range_choice",
            "input": x,
            "min_inclusive": lo,
            "max_exclusive": hi,
            "when_in_range": inside,
            "when_out_of_range": outside,
        }

    depth = {
        "type": "minecraft:add",
        "left": field("offset"),
        "right": {
            "type": "minecraft:gradient",
            "axis": "y",
            "from_coordinate": -64,
            "to_coordinate": 448,
            "from_value": 1.5 + 0.5 / 128,
            "to_value": -2.5 + 0.5 / 128,
        },
    }
    skin = {
        "type": "minecraft:clamp",
        "min": -1.0,
        "max": 1.0,
        "input": {"type": "minecraft:mul", "left": 4.0, "right": depth},
    }
    calm = field("calm")
    mixed = {
        "type": "minecraft:lerp",
        "alpha": calm,
        "first": skin,
        "second": original,
    }
    return choose(
        calm,
        0.0,
        1.0,
        choose(depth, -64.0, 3.5 / 128, mixed, original),
        original,
    )


def water_cave_buffer_density(original, mode: str, version: str) -> dict:
    """Thin solid shell under rivers and lakes: `max(vanilla, buffer)`.

    `litospherity:water_cave_buffer` returns `-1e6` outside the shell (leaving
    the vanilla density intact) and `1.0` inside it (solid), so vanilla noise
    caves and aquifers cannot undercut the bed or the banks of our water
    bodies. Only the water-update versions change terrain (`v1-dev-w` and
    `v1-dev-w2`; без обёртки у W2 ванильные аквайферы заливают срезанные
    ниже моря сухие колонки «колодцами» на Y=62).
    """
    if version not in ("v1-dev-w", "v1-dev-w2"):
        return original
    return {
        "type": "minecraft:max",
        "left": original,
        "right": {
            "type": "litospherity:water_cave_buffer",
            "mode": mode,
            "version": version,
        },
    }


def generate(
    jar_path: str | Path,
    out_dir: str | Path,
    version: str = "v1-dev-w",
    water: bool = True,
) -> None:
    out = Path(out_dir)
    # Clean previously generated resource trees so stale overrides cannot linger.
    for sub in ("data", "assets"):
        target = out / sub
        if target.exists():
            shutil.rmtree(target)

    get = vanilla(jar_path)
    settings_base = get("worldgen/noise_settings/overworld.json")
    dim_base = get("dimension_type/overworld.json")
    preset_base = get("worldgen/world_preset/normal.json")
    base_3d_noise = get("worldgen/density_function/overworld/base_3d_noise.json")
    derived_vanilla = {
        name: get(f"worldgen/density_function/overworld/{name}.json")
        for name in DERIVED_VANILLA_DFS
    }

    for mode in MODES:
        # 1. Core column fields in our own namespace.
        for df_name, field_name in FIELD_DF_MAP.items():
            write(
                out,
                f"data/litospherity/worldgen/density_function/{mode}/{df_name}.json",
                field_node(field_name, mode, version),
            )

        # 2. Calm-masked base_3d_noise in our own namespace (never touches minecraft:*).
        write(
            out,
            f"data/litospherity/worldgen/density_function/{mode}/base_3d_noise.json",
            {
                "type": "minecraft:mul",
                "left": field_node("calm", mode, version),
                "right": base_3d_noise,
            },
        )

        # 3. Derived overworld density functions rewritten to our namespace.
        for df_name, body in derived_vanilla.items():
            write(
                out,
                f"data/litospherity/worldgen/density_function/{mode}/{df_name}.json",
                rewrite_overworld_refs(body, mode),
            )

        # 4. Mode-specific noise_settings.
        s = json.loads(json.dumps(settings_base))
        s["noise_router"] = rewrite_overworld_refs(s["noise_router"], mode)
        s["aquifers"] = rewrite_overworld_refs(s["aquifers"], mode)
        if "debug_functions" in s:
            s["debug_functions"] = rewrite_overworld_refs(s["debug_functions"], mode)
        s["aquifers"]["lava"] = {
            "type": "litospherity:lava_aquifer",
            "mode": mode,
            "version": version,
        }
        s["noise_router"]["final_density"] = water_cave_buffer_density(
            calm_surface_density_for_mode(
                s["noise_router"]["final_density"],
                mode=mode,
                version=version,
            ),
            mode=mode,
            version=version,
        )
        if mode == "scientific":
            s["noise"]["min_y"] = -64
            s["noise"]["height"] = 512
        write(out, f"data/litospherity/worldgen/noise_settings/{mode}.json", s)

        # 5. World preset (visible in "World Type" via minecraft:normal tag).
        p = json.loads(json.dumps(preset_base))
        ow = p["dimensions"]["minecraft:overworld"]
        ow["generator"]["settings"] = f"litospherity:{mode}"
        if mode == "scientific":
            ow["type"] = "litospherity:scientific"
        write(out, f"data/litospherity/worldgen/world_preset/{mode}.json", p)

    # 6. Tall scientific dimension_type (512 blocks from y=-64, Д-113).
    dim_sci = dict(dim_base)
    dim_sci["min_y"] = -64
    dim_sci["height"] = 512
    dim_sci["logical_height"] = 384
    write(out, "data/litospherity/dimension_type/scientific.json", dim_sci)

    # 7. Register our presets in the "World Type" cycle without replacing vanilla ones.
    write(
        out,
        "data/minecraft/tags/worldgen/world_preset/normal.json",
        {
            "replace": False,
            "values": ["litospherity:gameplay", "litospherity:scientific"],
        },
    )

    # 8. Water feature and placed feature (Г5, `litospherity:water`), plus the
    # water flora feature (ВВ4, `litospherity:water_flora`).
    # Enabled by default: the published SDK (`sdk-7ec3f5b46c`) registers
    # `FeatureType` (I-3 `#21364`), so the feature JSON resolves. `--no-water`
    # leaves those files out (e.g. for a resources-only preview). The biome
    # modifiers are declared in code.
    if water:
        write(
            out,
            "data/litospherity/worldgen/feature/water.json",
            {"type": "litospherity:water", "version": version},
        )
        write(
            out,
            "data/litospherity/worldgen/placed_feature/water.json",
            {"feature": "litospherity:water", "placement": []},
        )
        write(
            out,
            "data/litospherity/worldgen/feature/water_flora.json",
            {"type": "litospherity:water_flora", "version": version},
        )
        write(
            out,
            "data/litospherity/worldgen/placed_feature/water_flora.json",
            {"feature": "litospherity:water_flora", "placement": []},
        )

    # 9. Localization for preset buttons.
    for lang, gp, sc in (
        ("en_us", "Litospherity: Gameplay", "Litospherity: Scientific"),
        ("ru_ru", "Литосферити: геймплейный", "Литосферити: научный"),
    ):
        write(
            out,
            f"assets/litospherity/lang/{lang}.json",
            {
                "generator.litospherity.gameplay": gp,
                "generator.litospherity.scientific": sc,
            },
        )


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate Horizon .hmod data/ and assets/.")
    parser.add_argument("server_jar", help="Path to vanilla Minecraft 26.3 server.jar")
    parser.add_argument("out_dir", help="Target directory (e.g. hmod)")
    parser.add_argument("--version", default="v1-dev-w", help="Generator version (default: v1-dev-w)")
    parser.add_argument(
        "--no-water",
        action="store_true",
        help="Omit the `litospherity:water` and `litospherity:water_flora` feature and placed-feature data",
    )
    args = parser.parse_args()
    generate(args.server_jar, args.out_dir, version=args.version, water=not args.no_water)


if __name__ == "__main__":
    main()
