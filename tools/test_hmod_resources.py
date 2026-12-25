"""Unit tests for tools/hmod_resources.py without requiring Mojang files in git."""
import json
import tempfile
import unittest
import zipfile
from pathlib import Path

from hmod_resources import (
    DERIVED_VANILLA_DFS,
    FIELD_DF_MAP,
    MODES,
    OWNED_DF_NAMES,
    calm_surface_density_for_mode,
    generate,
    water_cave_buffer_density,
)


def make_synthetic_server_jar(path: Path) -> None:
    with zipfile.ZipFile(path, "w") as z:
        z.writestr(
            "data/minecraft/worldgen/noise_settings/overworld.json",
            json.dumps(
                {
                    "noise": {"min_y": -64, "height": 384},
                    "aquifers": {
                        "lava": {"type": "minecraft:noise", "noise": "minecraft:aquifer_lava"},
                        "surface_level": "minecraft:overworld/preliminary_surface_level",
                        "exclusion": {
                            "type": "minecraft:sub",
                            "left": -0.225,
                            "right": "minecraft:overworld/erosion",
                        },
                    },
                    "debug_functions": [
                        {"function": "minecraft:overworld/final_density", "label": "N"},
                        {"function": "minecraft:overworld/continents", "label": "C"},
                    ],
                    "noise_router": {
                        "continents": "minecraft:overworld/continents",
                        "erosion": "minecraft:overworld/erosion",
                        "ridges": "minecraft:overworld/ridges",
                        "temperature": "minecraft:overworld/temperature",
                        "vegetation": "minecraft:overworld/vegetation",
                        "depth": "minecraft:overworld/depth",
                        "chunk_surface_level": "minecraft:overworld/chunk_surface_level",
                        "final_density": "minecraft:overworld/final_density",
                    },
                }
            ),
        )
        z.writestr(
            "data/minecraft/dimension_type/overworld.json",
            json.dumps({"min_y": -64, "height": 384, "logical_height": 384}),
        )
        z.writestr(
            "data/minecraft/worldgen/world_preset/normal.json",
            json.dumps(
                {
                    "dimensions": {
                        "minecraft:overworld": {
                            "type": "minecraft:overworld",
                            "generator": {
                                "type": "minecraft:noise",
                                "settings": "minecraft:overworld",
                                "biome_source": {
                                    "type": "minecraft:multi_noise",
                                    "preset": "minecraft:overworld",
                                },
                            },
                        }
                    }
                }
            ),
        )
        z.writestr(
            "data/minecraft/worldgen/density_function/overworld/base_3d_noise.json",
            json.dumps({"type": "minecraft:old_blended_noise"}),
        )
        derived = {
            "depth": {"type": "minecraft:add", "left": "minecraft:overworld/offset", "right": 0.0},
            "jaggedness": {
                "type": "minecraft:add",
                "left": "minecraft:overworld/continents",
                "right": "minecraft:overworld/ridges_folded",
            },
            "preliminary_surface_level": {
                "type": "minecraft:add",
                "left": "minecraft:overworld/factor",
                "right": "minecraft:overworld/offset",
            },
            "chunk_surface_level": "minecraft:overworld/preliminary_surface_level",
            "sloped_cheese": {
                "type": "minecraft:add",
                "left": "minecraft:overworld/base_3d_noise",
                "right": "minecraft:overworld/jaggedness",
            },
            "final_density": {
                "type": "minecraft:add",
                "left": "minecraft:overworld/sloped_cheese",
                "right": "minecraft:overworld/caves/noodle",
            },
        }
        for name, body in derived.items():
            z.writestr(
                f"data/minecraft/worldgen/density_function/overworld/{name}.json",
                json.dumps(body),
            )


def collect_strings(node, out):
    if isinstance(node, str):
        out.append(node)
    elif isinstance(node, dict):
        for v in node.values():
            collect_strings(v, out)
    elif isinstance(node, list):
        for v in node:
            collect_strings(v, out)


def collect_field_nodes(node, out):
    if isinstance(node, dict):
        if node.get("type") in ("litospherity:field", "litospherity:lava_aquifer"):
            out.append(node)
        for v in node.values():
            collect_field_nodes(v, out)
    elif isinstance(node, list):
        for v in node:
            collect_field_nodes(v, out)


class HmodResourcesTest(unittest.TestCase):
    def test_generate_is_isolated_from_vanilla_namespace(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            jar = root / "26.3.jar"
            out = root / "hmod"
            make_synthetic_server_jar(jar)
            generate(jar, out, version="v1-dev-w")

            # Water ships by default now that the published SDK registers
            # `FeatureType` (I-3 #21364) and the mod registers the feature.
            feature = json.loads(
                (out / "data/litospherity/worldgen/feature/water.json").read_text(encoding="utf-8")
            )
            self.assertEqual(
                feature, {"type": "litospherity:water", "version": "v1-dev-w"}
            )
            placed = json.loads(
                (out / "data/litospherity/worldgen/placed_feature/water.json").read_text(
                    encoding="utf-8"
                )
            )
            self.assertEqual(
                placed, {"feature": "litospherity:water", "placement": []}
            )

            # Water flora (ВВ4): feature + placed feature beside the water ones.
            flora = json.loads(
                (out / "data/litospherity/worldgen/feature/water_flora.json").read_text(
                    encoding="utf-8"
                )
            )
            self.assertEqual(
                flora, {"type": "litospherity:water_flora", "version": "v1-dev-w"}
            )
            flora_placed = json.loads(
                (
                    out / "data/litospherity/worldgen/placed_feature/water_flora.json"
                ).read_text(encoding="utf-8")
            )
            self.assertEqual(
                flora_placed,
                {"feature": "litospherity:water_flora", "placement": []},
            )

            # Rule 1 (ГА-3): zero overrides under data/minecraft/worldgen/density_function/
            mc_df = out / "data/minecraft/worldgen/density_function"
            self.assertFalse(mc_df.exists(), "must never override minecraft:* density functions")

            # Only the normal world_preset tag lives under data/minecraft/
            mc_files = sorted(
                p.relative_to(out).as_posix()
                for p in (out / "data/minecraft").rglob("*")
                if p.is_file()
            )
            self.assertEqual(mc_files, ["data/minecraft/tags/worldgen/world_preset/normal.json"])

            for mode in MODES:
                df_dir = out / f"data/litospherity/worldgen/density_function/{mode}"
                generated = {p.stem for p in df_dir.glob("*.json")}
                self.assertEqual(generated, set(OWNED_DF_NAMES))

                for p in df_dir.glob("*.json"):
                    data = json.loads(p.read_text(encoding="utf-8"))
                    strings = []
                    collect_strings(data, strings)
                    for s in strings:
                        if s.startswith("minecraft:overworld/"):
                            tail = s.split("minecraft:overworld/", 1)[1]
                            self.assertNotIn(
                                tail,
                                OWNED_DF_NAMES,
                                f"{p.name} still references vanilla {s}",
                            )
                    nodes = []
                    collect_field_nodes(data, nodes)
                    for n in nodes:
                        self.assertEqual(n["mode"], mode)
                        self.assertEqual(n["version"], "v1-dev-w")

                # final_density keeps vanilla caves untouched
                ns = json.loads(
                    (out / f"data/litospherity/worldgen/noise_settings/{mode}.json").read_text(
                        encoding="utf-8"
                    )
                )
                self.assertEqual(
                    ns["aquifers"]["surface_level"],
                    f"litospherity:{mode}/preliminary_surface_level",
                )
                self.assertEqual(
                    ns["aquifers"]["exclusion"]["right"],
                    f"litospherity:{mode}/erosion",
                )
                self.assertEqual(
                    ns["debug_functions"][0]["function"],
                    f"litospherity:{mode}/final_density",
                )
                self.assertEqual(
                    ns["debug_functions"][1]["function"],
                    f"litospherity:{mode}/continents",
                )
                fd = json.loads((df_dir / "final_density.json").read_text(encoding="utf-8"))
                self.assertEqual(fd["right"], "minecraft:overworld/caves/noodle")
                self.assertEqual(fd["left"], f"litospherity:{mode}/sloped_cheese")

                ns = json.loads(
                    (out / f"data/litospherity/worldgen/noise_settings/{mode}.json").read_text(
                        encoding="utf-8"
                    )
                )
                self.assertEqual(
                    ns["aquifers"]["lava"],
                    {"type": "litospherity:lava_aquifer", "mode": mode, "version": "v1-dev-w"},
                )
                if mode == "scientific":
                    self.assertEqual(ns["noise"]["height"], 512)
                    self.assertEqual(ns["noise"]["min_y"], -64)
                else:
                    self.assertEqual(ns["noise"]["height"], 384)

                preset = json.loads(
                    (out / f"data/litospherity/worldgen/world_preset/{mode}.json").read_text(
                        encoding="utf-8"
                    )
                )
                ow = preset["dimensions"]["minecraft:overworld"]
                self.assertEqual(ow["generator"]["settings"], f"litospherity:{mode}")
                self.assertEqual(
                    ow["type"],
                    "litospherity:scientific" if mode == "scientific" else "minecraft:overworld",
                )

            dim = json.loads(
                (out / "data/litospherity/dimension_type/scientific.json").read_text(encoding="utf-8")
            )
            self.assertEqual((dim["min_y"], dim["height"], dim["logical_height"]), (-64, 512, 384))

            generate(jar, out, version="v1-dev-w", water=False)
            self.assertFalse((out / "data/litospherity/worldgen/feature/water.json").exists())
            self.assertFalse(
                (out / "data/litospherity/worldgen/placed_feature/water.json").exists()
            )
            self.assertFalse(
                (out / "data/litospherity/worldgen/feature/water_flora.json").exists()
            )
            self.assertFalse(
                (
                    out / "data/litospherity/worldgen/placed_feature/water_flora.json"
                ).exists()
            )

    def test_water_cave_buffer_wraps_final_density(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            jar = root / "26.3.jar"
            out = root / "hmod"
            make_synthetic_server_jar(jar)
            generate(jar, out, version="v1-dev-w")

            for mode in MODES:
                ns = json.loads(
                    (out / f"data/litospherity/worldgen/noise_settings/{mode}.json").read_text(
                        encoding="utf-8"
                    )
                )
                fd = ns["noise_router"]["final_density"]
                self.assertEqual(fd["type"], "minecraft:max")
                self.assertEqual(
                    fd["right"],
                    {
                        "type": "litospherity:water_cave_buffer",
                        "mode": mode,
                        "version": "v1-dev-w",
                    },
                )
                # The calm wrapper stays inside the max, untouched.
                self.assertEqual(fd["left"]["type"], "minecraft:range_choice")

            wrapped = water_cave_buffer_density({"type": "minecraft:add"}, "gameplay", "v1-dev-w")
            self.assertEqual(wrapped["type"], "minecraft:max")
            self.assertEqual(wrapped["left"], {"type": "minecraft:add"})
            # W2 использует тот же буфер: без него ванильные аквайферы
            # заливают сухие колонки, срезанные ниже моря.
            wrapped_w2 = water_cave_buffer_density(
                {"type": "minecraft:add"}, "gameplay", "v1-dev-w2"
            )
            self.assertEqual(wrapped_w2["type"], "minecraft:max")
            self.assertEqual(wrapped_w2["right"]["version"], "v1-dev-w2")
            plain = {"type": "minecraft:add"}
            self.assertIs(water_cave_buffer_density(plain, "gameplay", "v1-dev-r2"), plain)

    def test_calm_wrapper_tags_mode_and_version(self):
        expr = calm_surface_density_for_mode("litospherity:gameplay/final_density", "gameplay", "v1-dev-w")
        nodes = []
        collect_field_nodes(expr, nodes)
        self.assertGreaterEqual(len(nodes), 2)
        for n in nodes:
            self.assertEqual(n["mode"], "gameplay")
            self.assertEqual(n["version"], "v1-dev-w")


if __name__ == "__main__":
    unittest.main()
