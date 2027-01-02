use std::path::Path;
use std::sync::{Arc, LazyLock};

use anyhow::anyhow;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::recomp::{RecompCatalogFetchedAt, RecompEntry, RecompTagKind};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};

use super::catalog::{
    build_catalog, list_date, load_catalog, parse_size, rl_game_contradicted, slug_of,
    BuildCatalogOptions, LoadCatalogDeps, RecompCatalog, RlGameText, FINDS_URL, PLANS_URL,
    RL_CATALOG_URL,
};
use super::http_cache::{CachedFetchDeps, Fetch, FetchRequest, FetchResponse, Headers};
use crate::logger::Logger;

// Fixtures: small excerpts of the real catalogs (decomp-buddy finds.json / plans.json and RecompLauncher's
// pc-catalog.json, November 2026), trimmed to the fields the catalog reads. A few entries are adjusted to reach a
// branch: the Mario Kart 64 recompilation's completeness is 'playable' (real: unknown) to reach the status tag, and
// the Sonic Unleashed title has a made-up second member whose game name differs and one from another console.
//
// PORT-NOTE: the TypeScript fixtures were object literals built with the `plan()` and `rlApp()` helpers below; here
// they are the same documents as JSON text (what those literals evaluate to), parsed once.

const ZELDA_SHA: &str = "d02b95f1cf5e4d44d6587fa6136c6db521f61aa41ba8700c05f91bea8b0a26d0";
const SPAGHETTI_SHA: &str = "bf7bd7cdb5f412c7b370af92949b9431ce7503968631f8cacd607933fb32aff3";

const FINDS_JSON: &str = r#"{
 "updatedAt": "2026-11-06T00:00:00Z",
 "games": [
  {
   "repo": "TwilitRealm/dusklight",
   "title": "The Legend of Zelda: Twilight Princess",
   "console": "GameCube",
   "notes": "Twilight Princess decompilation, natively on PC",
   "boxartUrl": "https://raw.githubusercontent.com/libretro-thumbnails/tp.png"
  }
 ]
}"#;

const PLANS_JSON: &str = r#"{
 "updatedAt": "2026-11-06T00:00:00Z",
 "plans": {
  "github:zelda64recomp/zelda64recomp": {
   "tag": "v1.2.2",
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "The Legend of Zelda: Majora's Mask",
       "console": "Nintendo 64",
       "build": {
        "method": "release",
        "release_asset": "Zelda64Recompiled-v1.2.2-Windows.zip",
        "release_tag": "v1.2.2",
        "executable": "Zelda64Recompiled.exe",
        "scanned": {
         "sha256": "d02b95f1cf5e4d44d6587fa6136c6db521f61aa41ba8700c05f91bea8b0a26d0",
         "size": 28940501
        }
       },
       "game_files": [
        {
         "label": "Majora's Mask US ROM",
         "description": "Your own legal copy of the US version of Majora's Mask for Nintendo 64.",
         "accepted_formats": [
          ".z64",
          ".n64",
          ".rom"
         ],
         "expected_filename": null,
         "how_provided": "in_app_picker",
         "drop_into": "Game Files",
         "kind": "game",
         "expected_region": "USA",
         "expected_hashes": [
          {
           "algo": "sha1",
           "value": "d6133ace5afaa0882cf214cf88daba39e266c078"
          }
         ],
         "expected_serial": null
        }
       ],
       "first_run": [
        "Extract the release asset to a folder",
        "Run Zelda64Recompiled.exe",
        "When prompted by the launcher, provide your US Majora's Mask ROM file"
       ],
       "notes": [
        "Only the US NTSC-U version of Majora's Mask is supported"
       ]
      }
     ]
    }
   },
   "facts": {
    "completeness": "unknown",
    "save_paths": [
     {
      "platform": "windows",
      "path": "%LOCALAPPDATA%\\Zelda64Recompiled\\saves"
     },
     {
      "platform": "linux",
      "path": "~/.config/Zelda64Recompiled/saves"
     }
    ],
    "health": {
     "archived": false,
     "dmca": false
    },
    "features": {
     "fps60": "…",
     "widescreen": "…",
     "mods": "…"
    }
   },
   "trust": {
    "license": "GNU General Public License v3.0"
   }
  },
  "github:harbourmasters/2ship2harkinian": {
   "tag": "5.0.1",
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "The Legend of Zelda: Majora's Mask",
       "console": "Nintendo 64",
       "build": {
        "method": "release",
        "release_asset": "2Ship-Battler-Bravo-Win64.zip",
        "release_tag": "5.0.1",
        "executable": "2ship.exe",
        "scanned": {
         "sha256": "a46664a01623ad5d7cc82d29a9889699f6a98c9501c7a959a089f34380c1f078",
         "size": 44976935
        }
       },
       "game_files": [],
       "first_run": [],
       "notes": []
      }
     ]
    }
   },
   "facts": {
    "completeness": "unknown",
    "save_paths": [],
    "health": {
     "archived": false,
     "dmca": false
    }
   },
   "trust": {}
  },
  "github:harbourmasters/spaghettikart": {
   "tag": "1.0.0",
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "Mario Kart 64",
       "console": "Nintendo 64",
       "build": {
        "method": "release",
        "release_asset": "spaghetti-windows.zip",
        "release_tag": "1.0.0",
        "executable": "Spaghettify.exe",
        "scanned": {
         "sha256": "bf7bd7cdb5f412c7b370af92949b9431ce7503968631f8cacd607933fb32aff3",
         "size": 7806456
        }
       },
       "game_files": [
        {
         "label": "Mario Kart 64 US ROM",
         "description": "Your own legally obtained dump of the US version of Mario Kart 64 in .z64 format",
         "accepted_formats": [
          ".z64"
         ],
         "how_provided": "in_app_picker",
         "drop_into": "Game Files",
         "kind": "game",
         "expected_region": "USA",
         "expected_hashes": [
          {
           "algo": "sha1",
           "value": "579c48e211ae952530ffc8738709f078d5dd215e"
          }
         ]
        }
       ],
       "first_run": [
        "Extract spaghetti-windows.zip to a folder",
        "Select your US Mario Kart 64 ROM when prompted"
       ],
       "notes": [
        "Only the US version of the ROM is supported"
       ]
      }
     ]
    }
   },
   "facts": {
    "completeness": "unknown",
    "save_paths": [],
    "health": {
     "archived": false,
     "dmca": false
    }
   },
   "trust": {}
  },
  "gitlab:sonicdcer/mariokart64recomp": {
   "tag": "v0.9.2",
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "Mario Kart 64",
       "console": "Nintendo 64",
       "build": {
        "method": "release",
        "release_asset": "MarioKart64Recompiled-v0.9.2-Windows-RelWithDebInfo.zip",
        "release_tag": "v0.9.2",
        "executable": "MarioKart64Recompiled.exe",
        "scanned": {
         "sha256": "4b41226ad7d4c6012878194fa88fe1a83c1fa8f425dfbaa2a7ea87eb01c1c2b4",
         "size": 23847630
        }
       },
       "game_files": [
        {
         "label": "Mario Kart 64 US ROM",
         "accepted_formats": [
          ".z64",
          ".n64",
          ".rom"
         ],
         "how_provided": "in_app_picker",
         "drop_into": "Game Files",
         "kind": "game",
         "expected_region": "USA",
         "expected_hashes": []
        }
       ],
       "first_run": [],
       "notes": []
      }
     ]
    }
   },
   "facts": {
    "completeness": "playable",
    "save_paths": [
     {
      "platform": "windows",
      "path": "%LOCALAPPDATA%\\MarioKart64Recompiled\\saves"
     }
    ],
    "health": {
     "archived": false,
     "dmca": false
    }
   },
   "trust": {}
  },
  "github:hedge-dev/unleashedrecomp": {
   "tag": "v1.0.3",
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "Sonic Unleashed",
       "console": "Xbox 360",
       "build": {
        "method": "release",
        "release_asset": "UnleashedRecomp-Windows.zip",
        "release_tag": "v1.0.3",
        "executable": "UnleashedRecomp.exe",
        "scanned": {
         "sha256": "65793fbf3bfa392703275d3a1759bea20bc3d62f3bb39b066b85e5e7fb2d5d32",
         "size": 53386467
        }
       },
       "game_files": [
        {
         "label": "Sonic Unleashed game disc/files",
         "description": "Files from your own legally owned copy of Sonic Unleashed for Xbox 360 (US or EU version).",
         "accepted_formats": [
          ".iso",
          ".gcm",
          "folder"
         ],
         "how_provided": "in_app_picker",
         "drop_into": "Game Files",
         "kind": "game",
         "expected_region": "USA",
         "expected_hashes": []
        },
        {
         "label": "Title Update",
         "description": "The Title Update for Sonic Unleashed (Xbox 360), required for the game to function.",
         "accepted_formats": [],
         "how_provided": "in_app_picker",
         "drop_into": "Game Files",
         "kind": "update",
         "expected_region": "any",
         "expected_hashes": []
        },
        {
         "label": "DLC (Adventure Packs)",
         "description": "Optional but highly recommended DLC Adventure Packs for Sonic Unleashed (Xbox 360).",
         "accepted_formats": [],
         "how_provided": "in_app_picker",
         "drop_into": "Game Files",
         "kind": "dlc",
         "expected_region": "any",
         "expected_hashes": []
        }
       ],
       "first_run": [],
       "notes": []
      }
     ]
    }
   },
   "facts": {
    "completeness": "unknown",
    "save_paths": [],
    "health": {
     "archived": false,
     "dmca": false
    }
   },
   "trust": {}
  },
  "github:twilitrealm/dusklight": {
   "tag": "v2.0.3",
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "The Legend of Zelda: Twilight Princess",
       "console": "Nintendo GameCube",
       "build": {
        "method": "release",
        "release_asset": "Dusklight-v2.0.3-win32-x86_64.zip",
        "release_tag": "v2.0.3",
        "executable": "dusklight.exe",
        "scanned": {
         "sha256": "ac63514eeb13cd4e9bd22be02dabee4952d1331a78f0496326bba2b577b12caf",
         "size": 56037777
        }
       },
       "game_files": [
        {
         "label": "GameCube disc image",
         "description": "A disc image from your legally owned GameCube copy of Twilight Princess",
         "accepted_formats": [
          ".iso",
          ".gcm",
          ".rvz",
          ".wia",
          ".wbfs",
          ".ciso",
          ".gcz"
         ],
         "how_provided": "command_line",
         "drop_into": "Game Files",
         "notes": "Pass via --dvd flag when running the executable",
         "kind": "game",
         "expected_region": "any",
         "expected_hashes": []
        }
       ],
       "first_run": [],
       "notes": []
      }
     ]
    }
   },
   "facts": {
    "completeness": "unknown",
    "save_paths": [],
    "health": {
     "archived": false,
     "dmca": false
    }
   },
   "trust": {
    "license": "Creative Commons Zero v1.0 Universal"
   }
  },
  "github:dogparty/ipodclickwheelrecomps": {
   "tag": "v1.0.1",
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "The Sims Bowling",
       "console": "Apple iPod Classic",
       "build": {
        "method": "release",
        "release_asset": "bowling-1.0.1-windows-x64.zip",
        "release_tag": "v1.0.1",
        "executable": null,
        "scanned": {
         "sha256": "e42032432b9be38375fcddfa6c091ec5d7baf4ba4b118ba8c3c6df891ad77c47",
         "size": 12364630
        }
       },
       "game_files": [
        {
         "label": "The Sims Bowling decrypted game folder (1500C)",
         "how_provided": "in_app_picker",
         "drop_into": "Game Files",
         "kind": "game",
         "accepted_formats": [
          "folder"
         ]
        }
       ]
      },
      {
       "game_title": "Mini Golf",
       "console": "Apple iPod Classic",
       "build": {
        "method": "release",
        "release_asset": "minigolf-1.0.1-windows-x64.zip",
        "release_tag": "v1.0.1",
        "executable": null,
        "scanned": {
         "sha256": "e52d24f09ef6fa6dc22e82b0d3b426484c40afeeccb47d3f20d9c61a3af0baa3",
         "size": 6457432
        }
       },
       "game_files": []
      }
     ]
    }
   },
   "facts": {
    "completeness": "unknown",
    "save_paths": [],
    "health": {
     "archived": true,
     "dmca": false
    }
   }
  },
  "github:open-goal/launcher": {
   "tag": "v2.11.2",
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "Jak and Daxter: The Precursor Legacy",
       "console": "Sony PlayStation 2",
       "build": {
        "method": "release",
        "release_asset": "OpenGOAL-Launcher_2.11.2_x64_en-US.msi",
        "release_tag": "v2.11.2",
        "executable": "OpenGOAL Launcher.exe"
       },
       "game_files": []
      }
     ]
    }
   },
   "facts": {
    "completeness": "unknown",
    "save_paths": [],
    "health": {
     "archived": false,
     "dmca": false
    }
   },
   "trust": {}
  },
  "github:gtteancum/opengtps1": {
   "tag": "v0.9b",
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "Gran Turismo 2",
       "console": "PlayStation",
       "build": {
        "method": "release",
        "release_asset": "OpenGTPS1-0.9b-win-x64.zip",
        "release_tag": "v0.9b",
        "executable": "GranTurismo2PC.exe",
        "gone": "2026-10-27"
       },
       "game_files": []
      }
     ]
    }
   },
   "facts": {
    "completeness": "unknown",
    "save_paths": [],
    "health": {
     "archived": false,
     "dmca": false
    }
   },
   "trust": {}
  },
  "github:hezkore/hez-gta-re3": {
   "tag": "v1",
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "Grand Theft Auto III",
       "console": "PC (Windows)",
       "build": {
        "method": "release",
        "release_asset": "gta3.zip",
        "release_tag": "v1",
        "executable": "gta3.exe"
       },
       "game_files": []
      }
     ]
    }
   },
   "facts": {
    "completeness": "unknown",
    "save_paths": [],
    "health": {
     "archived": false,
     "dmca": true
    }
   },
   "trust": {}
  },
  "github:pret/pokeheartgold": {
   "tag": null,
   "targets": {
    "windows": {
     "redirect_repo": null,
     "games": [
      {
       "game_title": "Pokémon HeartGold",
       "console": "Nintendo DS",
       "build": {
        "method": "source",
        "release_asset": null,
        "release_tag": null,
        "executable": null
       },
       "game_files": []
      }
     ]
    }
   },
   "facts": {
    "completeness": "unknown",
    "save_paths": [],
    "health": {
     "archived": false,
     "dmca": false
    }
   },
   "trust": {}
  }
 }
}"#;

const RL_JSON: &str = r#"{
 "catalogVersion": 1,
 "platform": "pc",
 "origins": [
  {
   "id": "n64",
   "name": "Nintendo 64"
  }
 ],
 "titles": [
  {
   "id": "mario-kart-64",
   "name": "Mario Kart 64",
   "origin": "n64",
   "pick": "pc:mariokart64recomp",
   "pc": [
    "spaghettikart",
    "mariokart64recomp",
    "mariokart64recomp-2"
   ],
   "ps5": []
  },
  {
   "id": "the-legend-of-zelda-majora-s-mask",
   "name": "The Legend of Zelda: Majora's Mask",
   "origin": "n64",
   "pick": "pc:zelda64recomp",
   "pc": [
    "zelda64recomp",
    "2ship2harkinian"
   ],
   "ps5": []
  },
  {
   "id": "sonic-unleashed",
   "name": "Sonic Unleashed",
   "origin": "x360",
   "pick": "pc:unleashedrecomp",
   "pc": [
    "unleashedrecomp",
    "unleashed-hd-port",
    "unleashed-ps3-port"
   ],
   "ps5": []
  }
 ],
 "apps": [
  {
   "systems": [
    "windows",
    "linux",
    "macos"
   ],
   "tags": [
    "High FPS",
    "Widescreen",
    "Gyro",
    "Mods",
    "HD Textures"
   ],
   "features": [
    "High frame rate support",
    "Widescreen and ultrawide"
   ],
   "license": "GPL-3.0",
   "description": "",
   "id": "zelda64recomp",
   "name": "Zelda 64: Recompiled",
   "game": "The Legend of Zelda: Majora's Mask",
   "origin": "n64",
   "repo": "Zelda64Recomp/Zelda64Recomp",
   "version": "1.2.2",
   "released": "2025-08-27",
   "size": "28 MB",
   "downloads": 396694,
   "stars": 7692,
   "blurb": "Majora's Mask as a native PC game: widescreen, high frame rates, mods and modern controls.",
   "author": "Zelda64Recomp",
   "icon": "https://recompstore.com/media/pc-zelda64recomp-icon-8be094b6.png",
   "cover": "https://recompstore.com/media/pc-zelda64recomp-cover-3c1c37be.jpg",
   "hero": "https://recompstore.com/media/pc-zelda64recomp-hero_web-3ffc0b23.jpg",
   "assets": {
    "windows": "Zelda64Recompiled-*-Windows.zip",
    "linux": "Zelda64Recompiled-*-Linux-X64.zip"
   },
   "tag": "v1.2.2",
   "files": {
    "macos": {
     "name": "Zelda64Recompiled-v1.2.2-macOS.zip",
     "sha256": "f369815d7ba2a1139a6fab8a0aa51c52e5f064dcfcce649eb888fdef9f648689",
     "scan": "green"
    }
   },
   "boot": {
    "kind": "portable",
    "start": "Zelda64Recompiled.exe",
    "files": {
     "how": "self",
     "accepts": "file",
     "what": "Your Majora's Mask ROM: the North American N64 version. Pick it in the game's main menu the first time."
    }
   },
   "title": "the-legend-of-zelda-majora-s-mask"
  },
  {
   "systems": [
    "windows",
    "linux"
   ],
   "tags": [],
   "features": [],
   "license": "",
   "description": "",
   "id": "2ship2harkinian",
   "name": "2 Ship 2 Harkinian",
   "game": "The Legend of Zelda: Majora's Mask",
   "origin": "n64",
   "repo": "2ship2harkinian/2ship2harkinian",
   "size": "43 MB",
   "stars": 2465,
   "downloads": 747269,
   "assets": {
    "windows": "2Ship-Battler-Bravo-Win64.zip"
   },
   "tag": "5.0.1",
   "released": "2026-08-25",
   "boot": {
    "start": "2ship.exe",
    "files": {
     "how": "folder",
     "folder": ".",
     "accepts": "file",
     "what": "Your Majora's Mask ROM (.z64, .n64 or .v64): the US N64 version (1.0) or the US GameCube version"
    }
   }
  },
  {
   "systems": [
    "windows",
    "linux"
   ],
   "tags": [
    "Mods"
   ],
   "features": [
    "Custom asset mods",
    "Alternate assets toggle",
    "Keyboard and controller"
   ],
   "license": "",
   "description": "",
   "id": "spaghettikart",
   "name": "SpaghettiKart",
   "game": "Mario Kart 64",
   "origin": "n64",
   "repo": "HarbourMasters/SpaghettiKart",
   "released": "2026-02-25",
   "size": "7 MB",
   "downloads": 251048,
   "stars": 2494,
   "blurb": "Mario Kart 64 as a native PC game, with widescreen, high frame rates and mods.",
   "author": "HarbourMasters",
   "assets": {
    "windows": "spaghetti-windows.zip"
   },
   "tag": "1.0.0",
   "boot": {
    "kind": "portable",
    "start": "Spaghettify.exe",
    "files": {
     "how": "folder",
     "folder": ".",
     "accepts": "file",
     "contains": [
      "mk64.us.z64"
     ],
     "region": "E",
     "n64_id": "KT",
     "what": "Your Mario Kart 64 N64 ROM, USA"
    },
    "player_note": "Pick your USA ROM once; the first start turns it into the game's files."
   },
   "title": "mario-kart-64"
  },
  {
   "systems": [
    "windows",
    "linux"
   ],
   "tags": [],
   "features": [],
   "license": "GPL-3.0",
   "description": "",
   "id": "mariokart64recomp",
   "name": "Mario Kart 64: Recompiled",
   "game": "Mario Kart 64",
   "origin": "n64",
   "repo": "sonicdcer/MarioKart64Recomp",
   "released": "2026-02-13",
   "size": "23 MB",
   "downloads": 30884,
   "stars": 633,
   "blurb": "Mario Kart 64 for PC (Windows/Linux/MacOS)",
   "author": "sonicdcer",
   "assets": {
    "windows": "MarioKart64Recompiled-*-Windows-RelWithDebInfo.zip"
   },
   "tag": "v0.9.2",
   "title": "mario-kart-64"
  },
  {
   "systems": [
    "windows",
    "linux"
   ],
   "tags": [],
   "features": [],
   "license": "",
   "description": "",
   "id": "mariokart64recomp-2",
   "name": "Mario Kart 64: Recompiled (copy)",
   "game": "Mario Kart 64",
   "origin": "n64",
   "repo": "sonicdcer/MarioKart64Recomp",
   "assets": {
    "windows": "MarioKart64Recompiled-*-Windows-RelWithDebInfo.zip"
   },
   "tag": "v0.9.2"
  },
  {
   "systems": [
    "windows",
    "linux"
   ],
   "tags": [
    "High FPS",
    "60 FPS",
    "Widescreen",
    "Achievements",
    "Mods"
   ],
   "features": [],
   "license": "",
   "description": "",
   "id": "unleashedrecomp",
   "name": "Unleashed Recompiled",
   "game": "Sonic Unleashed",
   "origin": "x360",
   "repo": "hedge-dev/UnleashedRecomp",
   "size": "51 MB",
   "stars": 5375,
   "downloads": 750824,
   "assets": {
    "windows": "UnleashedRecomp-Windows.zip"
   },
   "tag": "v1.0.3",
   "released": "2025-04-03",
   "boot": {
    "kind": "portable",
    "start": "UnleashedRecomp.exe",
    "files": {
     "how": "self",
     "accepts": "folder or file",
     "what": "Your Sonic Unleashed Xbox 360 game and title update (DLC optional), as files or a folder"
    }
   }
  },
  {
   "systems": [
    "windows",
    "linux"
   ],
   "tags": [],
   "features": [],
   "license": "",
   "description": "",
   "id": "unleashed-hd-port",
   "name": "Unleashed HD Port",
   "game": "Sonic Unleashed HD",
   "origin": "x360",
   "repo": "example-dev/unleashed-hd-port",
   "size": "60 MB",
   "stars": 12,
   "downloads": 100,
   "assets": {
    "windows": "unleashed-hd-*-win64.zip"
   },
   "tag": "v0.1.0"
  },
  {
   "systems": [
    "windows",
    "linux"
   ],
   "tags": [],
   "features": [],
   "license": "",
   "description": "",
   "id": "unleashed-ps3-port",
   "name": "Unleashed PS3 Port",
   "game": "Sonic Unleashed",
   "origin": "ps3",
   "repo": "example-dev/unleashed-ps3-port",
   "assets": {
    "windows": "unleashed-ps3-*-win64.zip"
   },
   "tag": "v0.2.0"
  },
  {
   "systems": [
    "windows"
   ],
   "tags": [],
   "features": [],
   "license": "",
   "description": "",
   "id": "engage-pc-recomp",
   "name": "Fire Emblem Engage Recomp",
   "game": "Fire Emblem Engage",
   "origin": "switch",
   "repo": "engage-pc-recomp/engage-pc-recomp",
   "host": "gitlab",
   "size": "",
   "stars": 24,
   "downloads": 0,
   "assets": {
    "windows": "Engage-Setup-*-windows.zip"
   },
   "tag": "engage-v0.1.0-alpha.6",
   "released": "2026-11-04"
  },
  {
   "systems": [
    "windows"
   ],
   "tags": [],
   "features": [],
   "license": "",
   "description": "",
   "id": "athelas",
   "name": "Athelas",
   "game": "The Lord of the Rings: The Fellowship of the Ring / The Two Towers / The Return of the King",
   "origin": "xbox",
   "repo": "Shagg88/Athelas",
   "size": "119 MB",
   "stars": 204,
   "downloads": 13930,
   "assets": {
    "windows": "Athelas-*.7z"
   },
   "tag": "1.8.4",
   "released": "2026-11-13",
   "boot": {
    "start": "Athelas.exe",
    "files": {
     "how": "self",
     "accepts": "folder or iso",
     "what": "Xbox LOTR games, US disc ISO or extracted"
    }
   },
   "games": [
    {
     "id": "fotr",
     "name": "The Lord of the Rings: The Fellowship of the Ring",
     "cover": "https://recompstore.com/media/pc-athelas-fotr-cover-5f2f91e3.jpg"
    },
    {
     "id": "ttt",
     "name": "The Lord of the Rings: The Two Towers",
     "cover": "https://recompstore.com/media/pc-athelas-ttt-cover-2e1c3e28.jpg"
    },
    {
     "id": "rotk",
     "name": "The Lord of the Rings: The Return of the King",
     "cover": "https://recompstore.com/media/pc-athelas-rotk-cover-d57ab88b.jpg"
    }
   ]
  },
  {
   "systems": [
    "macos"
   ],
   "tags": [],
   "features": [],
   "license": "",
   "description": "",
   "id": "gow2-recomp",
   "name": "God of War II Recomp",
   "game": "God of War II",
   "origin": "ps3",
   "repo": "andrebrumdev/gow2-recomp",
   "assets": {
    "macos": "gow2-recomp-*-b323750.zip"
   },
   "tag": "kit-macos-20260930",
   "soon": true
  },
  {
   "systems": [
    "windows",
    "linux"
   ],
   "tags": [],
   "features": [],
   "license": "",
   "description": "",
   "id": "sourceforge-thing",
   "name": "SourceForge project",
   "game": "Something",
   "origin": "pc",
   "repo": "sourceforge:something",
   "assets": {
    "windows": "x.zip"
   }
  }
 ]
}"#;

static FINDS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(FINDS_JSON).expect("the finds fixture"));
static PLANS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(PLANS_JSON).expect("the plans fixture"));
static RL: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(RL_JSON).expect("the RecompLauncher fixture"));

/// `{ ...base, ...over }`.
fn merge(base: Value, over: Value) -> Value {
    let mut out = base.as_object().cloned().unwrap_or_default();
    if let Value::Object(over) = over {
        for (key, value) in over {
            out.insert(key, value);
        }
    }
    Value::Object(out)
}

fn plan_with(game: Value, extra: Value) -> Value {
    let tag = game["build"]["release_tag"].clone();
    merge(
        json!({
            "tag": tag,
            "targets": { "windows": { "redirect_repo": null, "games": [game] } },
            "facts": { "completeness": "unknown", "save_paths": [], "health": { "archived": false, "dmca": false } },
            "trust": {}
        }),
        extra,
    )
}

fn plan(game: Value) -> Value {
    plan_with(game, json!({}))
}

fn rl_app(app: Value) -> Value {
    merge(
        json!({
            "systems": ["windows", "linux"],
            "tags": [],
            "features": [],
            "license": "",
            "description": ""
        }),
        app,
    )
}

fn fetched() -> RecompCatalogFetchedAt {
    RecompCatalogFetchedAt {
        decomp_buddy: Some("2026-11-14T10:00:00.000Z".to_string()),
        recomplauncher: Some("2026-11-14T10:00:01.000Z".to_string()),
    }
}

/// `build({ finds, plans, rl })`: None is a document that is missing (`undefined`), `Value::Null` one that is null.
fn build_with(finds: Option<Value>, plans: Option<Value>, rl: Option<Value>) -> RecompCatalog {
    build_catalog(BuildCatalogOptions {
        finds,
        plans,
        rl,
        fetched_at: fetched(),
        offline: Vec::new(),
    })
}

/// `build()`: the three fixtures.
fn build() -> RecompCatalog {
    build_with(Some(FINDS.clone()), Some(PLANS.clone()), Some(RL.clone()))
}

fn entry<'a>(c: &'a RecompCatalog, id: &str) -> &'a RecompEntry {
    c.entries.get(id).unwrap_or_else(|| {
        panic!(
            "no entry {id}; have {}",
            c.entries.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })
}

fn v(value: &impl Serialize) -> Value {
    serde_json::to_value(value).expect("serializable")
}

/// vitest's `toMatchObject`: every expected property is there with that value (objects are compared the same way,
/// lists item by item).
fn matches_object(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => expected
            .iter()
            .all(|(key, want)| actual.get(key).is_some_and(|got| matches_object(got, want))),
        (Value::Array(actual), Value::Array(expected)) => {
            actual.len() == expected.len()
                && actual
                    .iter()
                    .zip(expected)
                    .all(|(got, want)| matches_object(got, want))
        }
        _ => actual == expected,
    }
}

fn assert_match(actual: &impl Serialize, expected: Value) {
    let actual = v(actual);
    assert!(
        matches_object(&actual, &expected),
        "expected {actual:#} to match {expected:#}"
    );
}

fn sorted<'a>(ids: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    let mut out: Vec<String> = ids.into_iter().cloned().collect();
    out.sort();
    out
}

fn labels(e: &RecompEntry) -> Vec<&str> {
    e.tags.iter().map(|t| t.label.as_str()).collect()
}

fn tag_kind(e: &RecompEntry, label: &str) -> Option<RecompTagKind> {
    e.tags.iter().find(|t| t.label == label).map(|t| t.kind)
}

fn title_entries(c: &RecompCatalog, key: &str) -> Option<Vec<String>> {
    c.titles.get(key).map(|t| t.entries.clone())
}

fn sorted_title_entries(c: &RecompCatalog, key: &str) -> Option<Vec<String>> {
    c.titles.get(key).map(|t| sorted(&t.entries))
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|id| id.to_string()).collect()
}

// --- buildCatalog: which entries ---------------------------------------------------------------------------------

#[test]
fn keeps_windows_releases_from_both_catalogs_and_nothing_else() {
    let c = build();
    let mut expected = ids(&[
        "github:zelda64recomp/zelda64recomp",
        "github:harbourmasters/2ship2harkinian",
        "github:harbourmasters/spaghettikart",
        "gitlab:sonicdcer/mariokart64recomp",
        "github:hedge-dev/unleashedrecomp",
        "github:twilitrealm/dusklight",
        "github:dogparty/ipodclickwheelrecomps#the-sims-bowling",
        "github:dogparty/ipodclickwheelrecomps#mini-golf",
        "github:open-goal/launcher",
        "github:example-dev/unleashed-hd-port",
        "github:example-dev/unleashed-ps3-port",
        "gitlab:engage-pc-recomp/engage-pc-recomp",
        "github:shagg88/athelas#the-lord-of-the-rings-the-fellowship-of-the-ring",
        "github:shagg88/athelas#the-lord-of-the-rings-the-two-towers",
        "github:shagg88/athelas#the-lord-of-the-rings-the-return-of-the-king",
    ]);
    expected.sort();
    assert_eq!(sorted(c.entries.keys()), expected);
}

#[test]
fn skips_taken_down_source_only_vanished_coming_soon_and_unsupported_host_projects() {
    let c = build();
    let ids = c.entries.keys().cloned().collect::<Vec<_>>().join(" ");
    assert!(!ids.contains("hez-gta-re3"));
    assert!(!ids.contains("pokeheartgold"));
    assert!(!ids.contains("opengtps1"));
    assert!(!ids.contains("gow2-recomp"));
    assert!(!ids.contains("something"));
}

#[test]
fn indexes_entries_by_repo() {
    let c = build();
    assert_eq!(
        c.by_repo
            .get("github:dogparty/ipodclickwheelrecomps")
            .map(sorted),
        Some(ids(&[
            "github:dogparty/ipodclickwheelrecomps#mini-golf",
            "github:dogparty/ipodclickwheelrecomps#the-sims-bowling",
        ]))
    );
    assert_eq!(
        c.by_repo.get("gitlab:sonicdcer/mariokart64recomp"),
        Some(&ids(&["gitlab:sonicdcer/mariokart64recomp"]))
    );
}

#[test]
fn passes_fetch_times_and_offline_sources_through() {
    let offline = build_catalog(BuildCatalogOptions {
        finds: None,
        plans: None,
        rl: None,
        fetched_at: fetched(),
        offline: vec!["recomplauncher".to_string(), "recomplauncher".to_string()],
    });
    assert_eq!(offline.fetched_at, fetched());
    assert_eq!(offline.offline, vec!["recomplauncher".to_string()]);
    assert_eq!(offline.entries.len(), 0);
}

// --- buildCatalog: merging the two catalogs ----------------------------------------------------------------------

#[test]
fn fills_a_decomp_buddy_entry_with_recomplauncher_details() {
    let c = build();
    let z = entry(&c, "github:zelda64recomp/zelda64recomp");
    assert_match(
        z,
        json!({
            "name": "Zelda 64: Recompiled",
            "game": "The Legend of Zelda: Majora's Mask",
            "systemId": "n64",
            "console": "Nintendo 64",
            "host": "github",
            "repo": "Zelda64Recomp/Zelda64Recomp",
            "repoUrl": "https://github.com/Zelda64Recomp/Zelda64Recomp",
            "author": "Zelda64Recomp",
            "blurb": "Majora's Mask as a native PC game: widescreen, high frame rates, mods and modern controls.",
            "features": ["High frame rate support", "Widescreen and ultrawide"],
            "latestTag": "v1.2.2",
            "released": "2025-08-27",
            // exact bytes from the scan beat RecompLauncher's rounded "28 MB"
            "downloadBytes": 28940501,
            "stars": 7692,
            "downloads": 396694,
            "license": "GPL-3.0",
            "completeness": null,
            "recommended": true,
            "assetPattern": "Zelda64Recompiled-*-Windows.zip",
            "exe": "Zelda64Recompiled.exe",
            "installer": false,
            "scannedSha256": ZELDA_SHA,
            "savePaths": ["%LOCALAPPDATA%\\Zelda64Recompiled\\saves"],
            "iconUrl": "https://recompstore.com/media/pc-zelda64recomp-icon-8be094b6.png",
            "archived": false,
            "sources": ["decomp-buddy", "recomplauncher"]
        }),
    );
    // The checksum names its exact file (the pattern is a wildcard), so installs can apply it.
    let exact = Regex::new(r"^Zelda64Recompiled-.+-Windows\.zip$").unwrap();
    assert!(exact.is_match(z.scanned_asset.as_deref().unwrap_or("")));
    // RecompLauncher's own sha256 is for the macOS file: never used for Windows.
    assert_ne!(
        z.scanned_sha256.as_deref(),
        Some("f369815d7ba2a1139a6fab8a0aa51c52e5f064dcfcce649eb888fdef9f648689")
    );
    assert_eq!(
        labels(z),
        vec![
            "High FPS",
            "Widescreen",
            "Gyro",
            "Mods",
            "HD Textures",
            "Needs your game files"
        ]
    );
    assert_eq!(tag_kind(z, "Gyro"), Some(RecompTagKind::Feature));
    assert_eq!(
        tag_kind(z, "Needs your game files"),
        Some(RecompTagKind::Setup)
    );
}

#[test]
fn takes_how_a_game_file_is_provided_from_recomplauncher_and_the_hashes_from_decomp_buddy() {
    let c = build();
    let z = entry(&c, "github:zelda64recomp/zelda64recomp");
    assert_eq!(
        v(&z.needs),
        json!([
            {
                "id": "game",
                "label": "Majora's Mask US ROM",
                "description": "Your Majora's Mask ROM: the North American N64 version. Pick it in the game's main menu the first time.",
                "kind": "game",
                "how": "self",
                "accepts": "file",
                "formats": [".z64", ".n64", ".rom"],
                "optional": false,
                "hashes": [{ "algo": "sha1", "value": "d6133ace5afaa0882cf214cf88daba39e266c078" }],
                "region": "USA"
            }
        ])
    );
}

#[test]
fn places_a_rom_into_the_install_folder_with_the_name_recomplauncher_gives_easy_setup() {
    let c = build();
    let s = entry(&c, "github:harbourmasters/spaghettikart");
    assert_eq!(s.needs.len(), 1);
    assert_match(
        &s.needs[0],
        json!({
            "id": "game",
            "how": "folder",
            "folder": ".",
            "fileName": "mk64.us.z64",
            "region": "USA",
            "formats": [".z64"],
            "hashes": [{ "algo": "sha1", "value": "579c48e211ae952530ffc8738709f078d5dd215e" }]
        }),
    );
    assert_eq!(
        labels(s),
        vec!["Mods", "Needs your game files", "Easy setup"]
    );
    assert_eq!(
        s.setup_notes[0],
        "Pick your USA ROM once; the first start turns it into the game's files."
    );
    // Download / extract steps are PlayOut's job, not the player's.
    assert!(!s.setup_notes.join(" ").contains("Extract"));
    assert!(s
        .setup_notes
        .iter()
        .any(|n| n == "Only the US version of the ROM is supported"));
    assert_eq!(
        s.features,
        vec![
            "Custom asset mods",
            "Alternate assets toggle",
            "Keyboard and controller"
        ]
    );
}

#[test]
fn finds_a_project_recomplauncher_lists_under_its_old_owner_or_host() {
    let c = build();
    let ship = entry(&c, "github:harbourmasters/2ship2harkinian");
    assert_eq!(ship.name, "2 Ship 2 Harkinian");
    assert_eq!(ship.stars, Some(2465));
    assert_eq!(ship.repo, "harbourmasters/2ship2harkinian"); // decomp-buddy's (current) repo stays
    assert_match(&ship.needs[0], json!({ "how": "folder", "folder": "." }));

    let mk = entry(&c, "gitlab:sonicdcer/mariokart64recomp");
    assert_eq!(mk.host.as_str(), "gitlab");
    assert_eq!(
        mk.repo_url,
        "https://gitlab.com/sonicdcer/mariokart64recomp"
    );
    assert_eq!(mk.name, "Mario Kart 64: Recompiled"); // not the "-2" duplicate's name
    assert!(mk.recommended);
    assert!(!c.entries.contains_key("github:sonicdcer/mariokart64recomp"));
}

#[test]
fn keeps_the_update_and_dlc_needs_only_decomp_buddy_describes() {
    let c = build();
    let u = entry(&c, "github:hedge-dev/unleashedrecomp");
    let rows: Vec<(&str, &str, &str, &str, bool)> = u
        .needs
        .iter()
        .map(|n| {
            (
                n.id.as_str(),
                n.kind.as_str(),
                n.how.as_str(),
                n.accepts.as_str(),
                n.optional,
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("game", "game", "self", "either", false),
            ("update", "update", "self", "file", false),
            ("dlc", "dlc", "self", "file", true),
        ]
    );
    assert_eq!(u.needs[0].formats, vec![".iso", ".gcm"]);
    assert_eq!(u.needs[1].region, None); // "any"
    assert!(!u.tags.iter().any(|t| t.label == "Easy setup"));
}

#[test]
fn reads_a_decomp_buddy_only_entry() {
    let c = build();
    let d = entry(&c, "github:twilitrealm/dusklight");
    assert_match(
        d,
        json!({
            "name": "dusklight",
            "repo": "TwilitRealm/dusklight", // the spelling from finds.json
            "author": "TwilitRealm",
            "game": "The Legend of Zelda: Twilight Princess",
            "systemId": "gc",
            "console": "GameCube",
            "blurb": "Twilight Princess decompilation, natively on PC",
            "coverUrl": "https://raw.githubusercontent.com/libretro-thumbnails/tp.png",
            "iconUrl": null,
            "license": "Creative Commons Zero v1.0 Universal",
            "stars": null,
            "released": null,
            "downloadBytes": 56037777,
            "assetPattern": "Dusklight-v2.0.3-win32-x86_64.zip",
            "sources": ["decomp-buddy"]
        }),
    );
    assert_eq!(d.needs.len(), 1);
    assert_match(
        &d.needs[0],
        json!({
            "id": "game",
            "how": "flag",
            "flag": "--dvd",
            "accepts": "file",
            "optional": false
        }),
    );
    assert_eq!(labels(d), vec!["Needs your game files", "Easy setup"]);
}

#[test]
fn splits_a_multi_game_repo_into_one_entry_per_game() {
    let c = build();
    let bowling = entry(&c, "github:dogparty/ipodclickwheelrecomps#the-sims-bowling");
    assert_match(
        bowling,
        json!({
            "game": "The Sims Bowling",
            "systemId": "other",
            "console": "Apple iPod Classic",
            "assetPattern": "bowling-1.0.1-windows-x64.zip",
            "exe": null,
            "archived": true
        }),
    );
    assert_match(
        &bowling.needs[0],
        json!({ "accepts": "folder", "formats": [], "how": "self" }),
    );
    assert!(labels(bowling).contains(&"Archived"));
    assert_eq!(tag_kind(bowling, "Archived"), Some(RecompTagKind::Warning));
    let golf = entry(&c, "github:dogparty/ipodclickwheelrecomps#mini-golf");
    assert!(golf.needs.is_empty());
    assert_eq!(labels(golf), vec!["Archived"]);
}

#[test]
fn marks_installers() {
    let c = build();
    let jak = entry(&c, "github:open-goal/launcher");
    assert!(jak.installer);
    assert_eq!(jak.exe.as_deref(), Some("OpenGOAL Launcher.exe"));
    assert!(v(&jak.tags)
        .as_array()
        .unwrap()
        .contains(&json!({ "label": "Installer", "kind": "setup" })));
    assert_eq!(jak.scanned_sha256, None);
}

#[test]
fn adds_the_completeness_as_a_status_tag() {
    let c = build();
    let mk = entry(&c, "gitlab:sonicdcer/mariokart64recomp");
    assert_eq!(mk.completeness.map(|c| c.as_str()), Some("playable"));
    assert_eq!(
        v(&mk.tags[0]),
        json!({ "label": "Playable", "kind": "status" })
    );
}

#[test]
fn adds_projects_only_recomplauncher_lists() {
    let c = build();
    let fe = entry(&c, "gitlab:engage-pc-recomp/engage-pc-recomp");
    assert_match(
        fe,
        json!({
            "name": "Fire Emblem Engage Recomp",
            "game": "Fire Emblem Engage",
            "systemId": "switch",
            "host": "gitlab",
            "repoUrl": "https://gitlab.com/engage-pc-recomp/engage-pc-recomp",
            "latestTag": "engage-v0.1.0-alpha.6",
            "released": "2026-11-04",
            "downloadBytes": null,
            "scannedSha256": null,
            "needs": [],
            "sources": ["recomplauncher"]
        }),
    );
}

#[test]
fn splits_a_recomplauncher_collection_into_its_games_sharing_the_one_download() {
    let c = build();
    let athelas: Vec<&String> = c
        .entries
        .keys()
        .filter(|id| id.starts_with("github:shagg88/athelas#"))
        .collect();
    assert_eq!(athelas.len(), 3);
    let ttt = entry(
        &c,
        "github:shagg88/athelas#the-lord-of-the-rings-the-two-towers",
    );
    assert_match(
        ttt,
        json!({
            "name": "Athelas",
            "game": "The Lord of the Rings: The Two Towers",
            "systemId": "xbox",
            "assetPattern": "Athelas-*.7z",
            "exe": "Athelas.exe",
            "coverUrl": "https://recompstore.com/media/pc-athelas-ttt-cover-2e1c3e28.jpg",
            "downloadBytes": 119u64 * 1024 * 1024
        }),
    );
    assert_match(
        &ttt.needs[0],
        json!({ "how": "self", "accepts": "either", "formats": [".iso"] }),
    );
}

// --- buildCatalog: releases and checksums ------------------------------------------------------------------------

const SPAGHETTI: &str = "github:harbourmasters/spaghettikart";

fn with_spaghetti(patch: Value) -> RecompCatalog {
    let mut rl = RL.clone();
    let app = rl["apps"]
        .as_array_mut()
        .expect("apps")
        .iter_mut()
        .find(|a| a["id"] == "spaghettikart")
        .expect("the spaghettikart app");
    *app = merge(app.take(), patch);
    build_with(Some(FINDS.clone()), Some(PLANS.clone()), Some(rl))
}

#[test]
fn offers_the_newer_of_the_two_catalogs_releases_without_the_older_scan() {
    let c = with_spaghetti(json!({ "tag": "1.1.0", "released": "2026-10-01", "size": "8 MB" }));
    let s = entry(&c, SPAGHETTI);
    assert_eq!(s.latest_tag.as_deref(), Some("1.1.0"));
    assert_eq!(s.released.as_deref(), Some("2026-10-01"));
    assert_eq!(s.scanned_sha256, None);
    assert_eq!(s.download_bytes, Some(8 * 1024 * 1024));
}

#[test]
fn uses_recomplaunchers_windows_scan_for_its_newer_release_when_the_file_fits_the_pattern() {
    let sha = "aa".repeat(32);
    let fits = with_spaghetti(json!({
        "tag": "1.1.0",
        "files": { "windows": { "name": "spaghetti-windows.zip", "sha256": sha, "scan": "green" } }
    }));
    assert_eq!(
        entry(&fits, SPAGHETTI).scanned_sha256.as_deref(),
        Some(sha.as_str())
    );
    assert_eq!(
        entry(&fits, SPAGHETTI).scanned_asset.as_deref(),
        Some("spaghetti-windows.zip")
    );
    let other = with_spaghetti(json!({
        "tag": "1.1.0",
        "files": { "windows": { "name": "spaghetti-linux.zip", "sha256": sha, "scan": "green" } }
    }));
    assert_eq!(entry(&other, SPAGHETTI).scanned_sha256, None);
}

#[test]
fn passes_over_recomplaunchers_windows_file_when_it_is_the_games_server_with_its_scan_and_size() {
    let plain_catalog = with_spaghetti(json!({}));
    let plain = entry(&plain_catalog, SPAGHETTI);
    let side_catalog = with_spaghetti(json!({
        "size": "15 MB",
        "assets": { "windows": "Spaghetti-server-windows-x64.zip" },
        "files": {
            "windows": {
                "name": "Spaghetti-server-windows-x64.zip",
                "sha256": "bb".repeat(32),
                "scan": "green"
            }
        }
    }));
    let s = entry(&side_catalog, SPAGHETTI);
    assert!(plain
        .asset_pattern
        .as_deref()
        .is_some_and(|p| !p.is_empty()));
    assert_eq!(s.asset_pattern, plain.asset_pattern);
    assert_eq!(s.scanned_sha256, plain.scanned_sha256);
    assert_eq!(s.scanned_asset, plain.scanned_asset);
    assert_eq!(s.download_bytes, plain.download_bytes);
    assert_ne!(s.download_bytes, Some(15 * 1024 * 1024));
    // Nor its newer release (of the side piece) or the program it starts.
    let tagged_catalog = with_spaghetti(json!({
        "tag": "sdk-v9.0.0",
        "assets": { "windows": "spaghetti-mod-sdk-*.zip" },
        "boot": { "start": "sdk-tool.exe" }
    }));
    let tagged = entry(&tagged_catalog, SPAGHETTI);
    assert_eq!(tagged.latest_tag, plain.latest_tag);
    assert_ne!(tagged.exe.as_deref(), Some("sdk-tool.exe"));
}

#[test]
fn keeps_decomp_buddys_release_when_recomplaunchers_is_older() {
    let c = with_spaghetti(json!({ "tag": "0.9.0" }));
    let s = entry(&c, SPAGHETTI);
    assert_eq!(s.latest_tag.as_deref(), Some("1.0.0"));
    assert_eq!(s.scanned_sha256.as_deref(), Some(SPAGHETTI_SHA));
    assert_eq!(s.released, None);
}

#[test]
fn drops_the_scan_when_the_catalogs_asset_pattern_no_longer_fits_the_scanned_file() {
    let c = with_spaghetti(json!({ "assets": { "windows": "SpaghettiKart-*-win64.zip" } }));
    let s = entry(&c, SPAGHETTI);
    assert_eq!(s.latest_tag.as_deref(), Some("1.0.0"));
    assert_eq!(
        s.asset_pattern.as_deref(),
        Some("SpaghettiKart-*-win64.zip")
    );
    assert_eq!(s.scanned_sha256, None);
}

#[test]
fn uses_a_newer_release_decomp_buddy_saw_when_the_scanned_file_is_gone() {
    let mut plans = PLANS.clone();
    plans["plans"]["github:gtteancum/opengtps1"]["targets"]["windows"]["games"][0]["build"]
        ["next"] = json!({ "release_tag": "v0.9c", "release_asset": "OpenGTPS1-0.9c-win-x64.zip" });
    let c = build_with(Some(FINDS.clone()), Some(plans), Some(RL.clone()));
    let gt = entry(&c, "github:gtteancum/opengtps1");
    assert_match(
        gt,
        json!({
            "latestTag": "v0.9c",
            "assetPattern": "OpenGTPS1-0.9c-win-x64.zip",
            "scannedSha256": null,
            "systemId": "psx"
        }),
    );
}

// --- buildCatalog: titles ----------------------------------------------------------------------------------------

#[test]
fn groups_the_versions_of_one_game_recommended_first_then_by_stars() {
    let c = build();
    assert_eq!(
        c.titles.get("n64:mariokart64").map(v),
        Some(json!({
            "key": "n64:mariokart64",
            "game": "Mario Kart 64",
            "systemId": "n64",
            "console": "Nintendo 64",
            "entries": ["gitlab:sonicdcer/mariokart64recomp", "github:harbourmasters/spaghettikart"]
        }))
    );
    assert_eq!(
        title_entries(&c, "n64:legendofzeldamajorasmask"),
        Some(ids(&[
            "github:zelda64recomp/zelda64recomp",
            "github:harbourmasters/2ship2harkinian",
        ]))
    );
    assert!(!entry(&c, SPAGHETTI).recommended);
}

#[test]
fn joins_recomplaunchers_groupings_across_differing_names_but_not_across_consoles() {
    let c = build();
    let t = c.titles.get("xbox360:sonicunleashed");
    assert_eq!(t.map(|t| t.game.as_str()), Some("Sonic Unleashed"));
    assert_eq!(
        t.map(|t| t.entries.clone()),
        Some(ids(&[
            "github:hedge-dev/unleashedrecomp",
            "github:example-dev/unleashed-hd-port",
        ]))
    );
    assert!(!c.titles.contains_key("xbox360:sonicunleashedhd"));
    assert_eq!(
        title_entries(&c, "ps3:sonicunleashed"),
        Some(ids(&["github:example-dev/unleashed-ps3-port"]))
    );
}

#[test]
fn gives_every_entry_exactly_one_title() {
    let c = build();
    let mut seen: Vec<String> = c
        .titles
        .values()
        .flat_map(|t| t.entries.iter().cloned())
        .collect();
    seen.sort();
    assert_eq!(seen, sorted(c.entries.keys()));
}

#[test]
fn keeps_at_most_one_recommended_version_per_title() {
    let c = build();
    for t in c.titles.values() {
        let recommended = t
            .entries
            .iter()
            .filter(|id| entry(&c, id).recommended)
            .count();
        assert!(recommended <= 1);
    }
}

#[test]
fn orders_by_downloads_then_name_when_stars_tie() {
    let plans = json!({
        "plans": {
            "github:a/zeta": plan(json!({
                "game_title": "Doom",
                "console": "PC (MS-DOS)",
                "build": { "method": "release", "release_asset": "z.zip", "release_tag": "v1" }
            })),
            "github:b/alpha": plan(json!({
                "game_title": "DOOM",
                "console": "MS-DOS",
                "build": { "method": "release", "release_asset": "a.zip", "release_tag": "v1" }
            }))
        }
    });
    let c = build_with(Some(Value::Null), Some(plans), Some(Value::Null));
    assert_eq!(
        title_entries(&c, "pc:doom"),
        Some(ids(&["github:b/alpha", "github:a/zeta"]))
    );
}

// --- buildCatalog: bad input -------------------------------------------------------------------------------------

#[test]
fn survives_missing_malformed_and_hostile_documents() {
    // (not to throw)
    build_with(Some(json!("x")), Some(json!(42)), Some(json!([])));
    assert_eq!(
        build_with(Some(Value::Null), Some(Value::Null), Some(Value::Null))
            .entries
            .len(),
        0
    );
    let c = build_with(
        Some(json!({ "games": [null, 5, { "repo": "../../x" }] })),
        Some(json!({
            "plans": {
                "github:ok/repo": plan(json!({
                    "game_title": "Okay Game",
                    "console": "Nintendo 64",
                    "build": {
                        "method": "release",
                        "release_asset": "ok.zip",
                        "release_tag": "v1",
                        "executable": "../../Windows/System32/cmd.exe",
                        "scanned": { "sha256": "not-a-hash", "size": -5 }
                    },
                    "game_files": [
                        null,
                        {
                            "label": "ROM",
                            "how_provided": "folder",
                            "drop_into": "../../outside",
                            "kind": "weird",
                            "accepted_formats": ["z64", ".N64", "this is prose"],
                            "expected_hashes": [
                                { "algo": "sha1", "value": "nothex" },
                                { "algo": "md5", "value": "D41D8CD98F00B204E9800998ECF8427E" },
                                { "algo": "md4", "value": "abcd" }
                            ]
                        }
                    ]
                })),
                "github:bad": plan(json!({
                    "game_title": "x",
                    "build": { "method": "release", "release_asset": "a", "release_tag": "b" }
                })),
                "ftp:host/x": plan(json!({
                    "game_title": "x",
                    "build": { "method": "release", "release_asset": "a", "release_tag": "b" }
                })),
                "github:no/plan": null,
                "github:no/targets": { "targets": 5 }
            }
        })),
        Some(json!({
            "apps": [null, 5, {}, { "id": "x" }, { "id": "y", "repo": 42 }, { "id": "z", "repo": "a/b/c/d" }],
            "titles": [null, { "pick": 7, "pc": "x" }, { "pick": "pc:nope", "pc": ["nope"] }]
        })),
    );
    assert_eq!(
        c.entries.keys().cloned().collect::<Vec<_>>(),
        ids(&["github:ok/repo"])
    );
    let e = entry(&c, "github:ok/repo");
    assert_eq!(e.exe, None);
    assert_eq!(e.scanned_sha256, None);
    assert_eq!(e.download_bytes, None);
    assert_eq!(
        v(&e.needs),
        json!([
            {
                "id": "other",
                "label": "ROM",
                "description": "ROM",
                "kind": "other",
                "how": "self",
                "accepts": "file",
                "formats": [".z64", ".n64"],
                "optional": false,
                "hashes": [{ "algo": "md5", "value": "d41d8cd98f00b204e9800998ecf8427e" }]
            }
        ])
    );
}

// --- helpers -----------------------------------------------------------------------------------------------------

#[test]
fn parses_recomplauncher_sizes() {
    assert_eq!(parse_size(&json!("28 MB")), Some(28 * 1024 * 1024));
    assert_eq!(
        parse_size(&json!("1.5 GB")),
        Some((1.5 * 1024f64.powi(3)).round() as u64)
    );
    assert_eq!(parse_size(&json!("900 KB")), Some(900 * 1024));
    assert_eq!(parse_size(&json!("12 bytes")), Some(12));
    assert_eq!(parse_size(&json!(1234)), Some(1234));
    assert_eq!(parse_size(&json!("")), None);
    assert_eq!(parse_size(&json!("big")), None);
    assert_eq!(parse_size(&Value::Null), None);
}

#[test]
fn slugs_game_titles() {
    assert_eq!(slug_of("Pokémon SoulSilver"), "pokemon-soulsilver");
    assert_eq!(slug_of("Texas Hold'em"), "texas-hold-em");
    assert_eq!(slug_of("Split/Second"), "split-second");
    assert_eq!(slug_of("!!!"), "");
}

// --- loadCatalog -------------------------------------------------------------------------------------------------

#[derive(Clone)]
enum Route {
    Answer { status: u16, body: String },
    Error(&'static str),
}

fn answer(status: u16, body: impl Into<String>) -> Route {
    Route::Answer {
        status,
        body: body.into(),
    }
}

type Routes = IndexMap<String, Route>;
type Calls = Arc<Mutex<Vec<String>>>;

fn routes(finds: Route, plans: Route, rl: Route) -> Routes {
    IndexMap::from([
        (FINDS_URL.to_string(), finds),
        (PLANS_URL.to_string(), plans),
        (RL_CATALOG_URL.to_string(), rl),
    ])
}

fn ok_routes() -> Routes {
    routes(
        answer(200, FINDS.to_string()),
        answer(200, PLANS.to_string()),
        answer(200, RL.to_string()),
    )
}

fn fake_fetch(routes: Routes, calls: Calls) -> Fetch {
    Arc::new(move |request: FetchRequest| {
        let url = request.url.clone();
        calls.lock().push(url.clone());
        let route = routes.get(&url).cloned();
        async move {
            match route {
                None => Err(anyhow!("unexpected {url}")),
                Some(Route::Error(message)) => Err(anyhow!(message)),
                Some(Route::Answer { status: 304, .. }) => Ok(FetchResponse {
                    status: 304,
                    url: String::new(),
                    headers: Headers::new(),
                    body: None,
                }),
                Some(Route::Answer { status, body }) => {
                    Ok(FetchResponse::from_bytes(status, body.into_bytes()))
                }
            }
        }
        .boxed()
    })
}

fn load_deps(dir: &Path, fetch: Fetch, now: Option<i64>, force: bool) -> LoadCatalogDeps {
    let mut deps = CachedFetchDeps::new(dir, Logger::silent());
    deps.fetch = Some(fetch);
    deps.now = now.map(|now| Arc::new(move || now) as Arc<dyn Fn() -> i64 + Send + Sync>);
    LoadCatalogDeps {
        deps,
        force: force.then_some(true),
    }
}

fn no_calls() -> Calls {
    Arc::new(Mutex::new(Vec::new()))
}

fn sorted_calls(calls: &Calls) -> Vec<String> {
    let mut out = calls.lock().clone();
    out.sort();
    out
}

/// `Date.parse(text)` of an ISO time with a zone.
fn ms(text: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(text)
        .expect("an ISO time")
        .timestamp_millis()
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("recomp-catalog-")
        .tempdir()
        .expect("a temp dir")
}

#[tokio::test]
async fn fetches_the_three_documents_and_builds_the_catalog() {
    let dir = temp_dir();
    let now = ms("2026-11-14T10:00:00Z");
    let c = load_catalog(&load_deps(
        dir.path(),
        fake_fetch(ok_routes(), no_calls()),
        Some(now),
        false,
    ))
    .await
    .unwrap();
    assert_eq!(c.entries.len(), build().entries.len());
    assert!(c.offline.is_empty());
    assert_eq!(
        c.fetched_at,
        RecompCatalogFetchedAt {
            decomp_buddy: Some("2026-11-14T10:00:00.000Z".to_string()),
            recomplauncher: Some("2026-11-14T10:00:00.000Z".to_string()),
        }
    );
}

#[tokio::test]
async fn uses_the_day_old_cache_without_asking_and_revalidates_when_forced() {
    let dir = temp_dir();
    load_catalog(&load_deps(
        dir.path(),
        fake_fetch(ok_routes(), no_calls()),
        None,
        false,
    ))
    .await
    .unwrap();
    let calls = no_calls();
    let cached = load_catalog(&load_deps(
        dir.path(),
        fake_fetch(ok_routes(), calls.clone()),
        None,
        false,
    ))
    .await
    .unwrap();
    assert!(calls.lock().is_empty());
    assert!(!cached.entries.is_empty());
    let forced = load_catalog(&load_deps(
        dir.path(),
        fake_fetch(ok_routes(), calls.clone()),
        None,
        true,
    ))
    .await
    .unwrap();
    let mut all = ids(&[FINDS_URL, PLANS_URL, RL_CATALOG_URL]);
    all.sort();
    assert_eq!(sorted_calls(&calls), all);
    assert_eq!(forced.entries.len(), cached.entries.len());
}

#[tokio::test]
async fn leaves_out_a_source_that_cannot_be_reached_and_names_it() {
    let dir = temp_dir();
    let mut down = ok_routes();
    down.insert(
        RL_CATALOG_URL.to_string(),
        Route::Error("getaddrinfo ENOTFOUND"),
    );
    let c = load_catalog(&load_deps(
        dir.path(),
        fake_fetch(down, no_calls()),
        None,
        false,
    ))
    .await
    .unwrap();
    assert_eq!(c.offline, vec!["recomplauncher".to_string()]);
    assert_eq!(c.fetched_at.recomplauncher, None);
    assert_eq!(
        v(&entry(&c, "github:zelda64recomp/zelda64recomp").sources),
        json!(["decomp-buddy"])
    );
    assert!(!c
        .entries
        .contains_key("gitlab:engage-pc-recomp/engage-pc-recomp"));
}

#[tokio::test]
async fn uses_a_stale_cached_copy_when_the_host_is_down_and_says_so() {
    let dir = temp_dir();
    let t0 = ms("2026-11-10T00:00:00Z");
    load_catalog(&load_deps(
        dir.path(),
        fake_fetch(ok_routes(), no_calls()),
        Some(t0),
        false,
    ))
    .await
    .unwrap();
    let later = t0 + 3 * 24 * 60 * 60 * 1000;
    let down = || answer(503, "down");
    let c = load_catalog(&load_deps(
        dir.path(),
        fake_fetch(routes(down(), down(), down()), no_calls()),
        Some(later),
        false,
    ))
    .await
    .unwrap();
    let mut offline = c.offline.clone();
    offline.sort();
    assert_eq!(offline, ids(&["decomp-buddy", "recomplauncher"]));
    assert_eq!(c.entries.len(), build().entries.len());
    assert_eq!(
        c.fetched_at.decomp_buddy.as_deref(),
        Some("2026-11-10T00:00:00.000Z")
    );
}

#[tokio::test]
async fn never_lets_a_404_or_a_non_json_answer_replace_the_catalog_for_a_day() {
    let dir = temp_dir();
    let t0 = ms("2026-11-10T00:00:00Z");
    load_catalog(&load_deps(
        dir.path(),
        fake_fetch(ok_routes(), no_calls()),
        Some(t0),
        false,
    ))
    .await
    .unwrap();
    let later = t0 + 2 * 24 * 60 * 60 * 1000;
    let c = load_catalog(&load_deps(
        dir.path(),
        fake_fetch(
            routes(
                answer(404, "not found"),
                answer(200, "<html>Sign in to the Wi-Fi</html>"),
                answer(200, RL.to_string()),
            ),
            no_calls(),
        ),
        Some(later),
        false,
    ))
    .await
    .unwrap();
    // finds.json: the 404 fell back to the cached copy; plans.json: the portal page is rejected.
    assert_eq!(c.offline, vec!["decomp-buddy".to_string()]);
    assert!(!c.entries.contains_key("github:twilitrealm/dusklight"));
    entry(
        &c,
        "github:shagg88/athelas#the-lord-of-the-rings-the-two-towers",
    );
    // The rejected copy's metadata is gone, so the next load asks again (rather than trusting it for a day).
    let calls = no_calls();
    load_catalog(&load_deps(
        dir.path(),
        fake_fetch(ok_routes(), calls.clone()),
        Some(later + 1000),
        false,
    ))
    .await
    .unwrap();
    let mut asked = ids(&[FINDS_URL, PLANS_URL]);
    asked.sort();
    assert_eq!(sorted_calls(&calls), asked); // finds.json's copy is stale too
    let leftovers = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .any(|f| f.file_name().to_string_lossy().ends_with(".tmp"));
    assert!(!leftovers);
}

/// Not in the original: JSON.parse takes half a surrogate pair, serde_json does not (the PORT-NOTE of
/// `parse_document`).
#[tokio::test]
async fn keeps_a_catalog_whose_text_was_cut_in_the_middle_of_an_emoji() {
    let dir = temp_dir();
    let mut cut = RL.clone();
    for a in cut["apps"].as_array_mut().expect("apps") {
        if a["id"] == "zelda64recomp" {
            a["blurb"] = json!("Cut @HALF@");
        }
    }
    let body = cut.to_string().replace("@HALF@", "\\ud83d");
    assert!(body.contains("Cut \\ud83d"));
    let mut routes = ok_routes();
    routes.insert(RL_CATALOG_URL.to_string(), answer(200, body));
    let c = load_catalog(&load_deps(
        dir.path(),
        fake_fetch(routes, no_calls()),
        None,
        false,
    ))
    .await
    .unwrap();
    assert!(c.offline.is_empty());
    assert_eq!(
        entry(&c, "github:zelda64recomp/zelda64recomp").blurb,
        "Cut \u{FFFD}"
    );
}

#[tokio::test]
async fn reports_everything_offline_and_builds_nothing_with_no_network_and_no_cache() {
    let dir = temp_dir();
    let err = || Route::Error("offline");
    let c = load_catalog(&load_deps(
        dir.path(),
        fake_fetch(routes(err(), err(), err()), no_calls()),
        None,
        false,
    ))
    .await
    .unwrap();
    assert_eq!(c.entries.len(), 0);
    let mut offline = c.offline.clone();
    offline.sort();
    assert_eq!(offline, ids(&["decomp-buddy", "recomplauncher"]));
    assert_eq!(
        c.fetched_at,
        RecompCatalogFetchedAt {
            decomp_buddy: None,
            recomplauncher: None,
        }
    );
}

// --- buildCatalog: systems, tags and files across the two catalogs -----------------------------------------------

fn win_plan_with(game: &str, console: &str, asset: &str, tag: &str, extra: Value) -> Value {
    plan(json!({
        "game_title": game,
        "console": console,
        "build": merge(
            json!({ "method": "release", "release_asset": asset, "release_tag": tag }),
            extra,
        ),
        "game_files": [],
        "first_run": [],
        "notes": []
    }))
}

fn win_plan(game: &str, console: &str) -> Value {
    win_plan_with(game, console, "game-win64.zip", "v1.0", json!({}))
}

fn win_plan_asset(game: &str, console: &str, asset: &str) -> Value {
    win_plan_with(game, console, asset, "v1.0", json!({}))
}

fn rl_only(app: Value) -> Value {
    rl_app(merge(
        json!({ "assets": { "windows": "*-win64.zip" }, "tag": "v1.0" }),
        app,
    ))
}

#[test]
fn makes_one_pc_title_of_the_dos_and_windows_ports_of_a_game() {
    let c = build_with(
        Some(Value::Null),
        Some(
            json!({ "plans": { "github:a/chocolate-doom": win_plan("Doom", "IBM PC (MS-DOS)") } }),
        ),
        Some(json!({
            "apps": [
                rl_only(json!({ "id": "gzdoom", "name": "GZDoom", "game": "DOOM", "origin": "pc", "repo": "b/gzdoom" })),
                // RecompLauncher says 'pc' where decomp-buddy says MS-DOS: decomp-buddy's exact system is kept.
                rl_only(json!({
                    "id": "choc",
                    "name": "Chocolate",
                    "game": "Doom",
                    "origin": "pc",
                    "repo": "a/chocolate-doom"
                }))
            ]
        })),
    );
    assert_eq!(entry(&c, "github:a/chocolate-doom").system_id, "dos");
    assert_eq!(entry(&c, "github:b/gzdoom").system_id, "pc");
    assert_eq!(
        sorted_title_entries(&c, "pc:doom"),
        Some(ids(&["github:a/chocolate-doom", "github:b/gzdoom"]))
    );
    assert_match(
        c.titles.get("pc:doom").expect("the Doom title"),
        json!({ "systemId": "pc", "console": "PC" }),
    );
    assert!(!c.titles.contains_key("dos:doom"));
}

#[test]
fn keeps_decomp_buddys_arcade_board_over_recomplaunchers_plain_arcade() {
    let c = build_with(
        Some(Value::Null),
        Some(json!({
            "plans": {
                "github:a/spikeout-recomp": win_plan("SpikeOut: Final Edition", "Sega Model 3 (arcade)"),
                "github:a/kof98recomp": win_plan("The King of Fighters '98", "Neo Geo AES/MVS")
            }
        })),
        Some(json!({
            "apps": [
                rl_only(json!({
                    "id": "spikeout",
                    "game": "SpikeOut: Final Edition",
                    "origin": "arcade",
                    "repo": "a/spikeout-recomp"
                })),
                rl_only(json!({
                    "id": "kof98",
                    "game": "The King of Fighters '98",
                    "origin": "arcade",
                    "repo": "a/kof98recomp"
                })),
                rl_only(json!({
                    "id": "kof98-mame",
                    "game": "The King of Fighters '98",
                    "origin": "arcade",
                    "repo": "b/kof98"
                }))
            ]
        })),
    );
    assert_eq!(entry(&c, "github:a/spikeout-recomp").system_id, "model3");
    assert_eq!(entry(&c, "github:a/kof98recomp").system_id, "neogeo");
    // Every board is one arcade title, as a library game in any arcade folder sees it.
    assert_eq!(
        sorted_title_entries(&c, "arcade:kingoffighters98"),
        Some(ids(&["github:a/kof98recomp", "github:b/kof98"]))
    );
    assert_eq!(
        c.titles
            .get("arcade:spikeoutfinaledition")
            .map(|t| t.system_id.as_str()),
        Some("model3")
    );
}

#[test]
fn offers_only_recomplauncher_tags_with_a_windows_build_never_a_collections_for_one_game() {
    let sha = "cd".repeat(32);
    let game = |title: &str, asset: &str| -> Value {
        json!({
            "game_title": title,
            "console": "Xbox 360",
            "build": {
                "method": "release",
                "release_asset": asset,
                "release_tag": "v1.0",
                "scanned": { "sha256": sha, "size": 10 }
            }
        })
    };
    let c = build_with(
        Some(Value::Null),
        Some(json!({
            "plans": {
                "github:a/alttp-recomp": win_plan_with(
                    "A Link to the Past",
                    "SNES",
                    "alttp-0.1-win64.zip",
                    "v0.1",
                    json!({ "scanned": { "sha256": sha, "size": 10 } }),
                ),
                "github:a/coll": {
                    "tag": "v1.0",
                    "targets": {
                        "windows": {
                            "games": [game("Game One", "one-win64.zip"), game("Game Two", "two-win64.zip")]
                        }
                    },
                    "facts": { "health": {} },
                    "trust": {}
                }
            }
        })),
        Some(json!({
            "apps": [
                rl_app(json!({
                    "id": "alttp",
                    "game": "A Link to the Past",
                    "origin": "snes",
                    "repo": "a/alttp-recomp",
                    "systems": ["linux"],
                    "assets": { "linux": "alttp-*-linux.zip" },
                    "tag": "v0.12",
                    "released": "2026-10-01"
                })),
                rl_only(json!({
                    "id": "coll",
                    "game": "Game One",
                    "origin": "x360",
                    "repo": "a/coll",
                    "tag": "two-v3",
                    "released": "2026-10-01",
                    "games": [{ "name": "Game One" }, { "name": "Game Two" }]
                }))
            ]
        })),
    );
    assert_match(
        entry(&c, "github:a/alttp-recomp"),
        json!({ "latestTag": "v0.1", "scannedSha256": sha, "released": null }),
    );
    assert_match(
        entry(&c, "github:a/coll#game-one"),
        json!({ "latestTag": "v1.0", "scannedSha256": sha, "released": null }),
    );
}

#[test]
fn leaves_out_android_linux_and_arm_builds_filed_as_windows_ones() {
    let c = build_with(
        Some(Value::Null),
        Some(json!({
            "plans": {
                "github:a/driftdroid": win_plan_asset("Mario Kart Wii", "Nintendo Wii", "DriftDroid-v1.4.0.apk"),
                "github:a/wolfrpg": win_plan_asset("Wolfenstein RPG", "PC", "WolfensteinRPG-x86_64.AppImage"),
                "github:a/fine": win_plan_asset("Fine Game", "Nintendo Wii", "Fine-v1.0-universal.zip")
            }
        })),
        Some(json!({
            "apps": [
                rl_only(json!({
                    "id": "infamous2",
                    "game": "inFAMOUS 2",
                    "origin": "ps3",
                    "repo": "a/infamous2-recomp",
                    "assets": { "windows": "infamous2-recomp_*_aarch64.app.zip" }
                }))
            ]
        })),
    );
    assert_eq!(
        c.entries.keys().cloned().collect::<Vec<_>>(),
        ids(&["github:a/fine"])
    );
}

#[test]
fn takes_an_extracted_disc_folder_its_files_placed_straight_into_the_folder_named() {
    let c = build_with(
        Some(Value::Null),
        Some(Value::Null),
        Some(json!({
            "apps": [
                rl_only(json!({
                    "id": "skate3",
                    "game": "Skate 3",
                    "origin": "x360",
                    "repo": "a/skate3recomp",
                    "boot": {
                        "files": {
                            "how": "folder",
                            "folder": "game",
                            "accepts": "folder or iso",
                            "extract": "xdvdfs",
                            "contains": ["default.xex"]
                        }
                    }
                })),
                rl_only(json!({
                    "id": "sotn",
                    "game": "Castlevania: Symphony of the Night",
                    "origin": "ps1",
                    "repo": "a/symphonyrecomp",
                    "boot": {
                        "files": {
                            "how": "folder",
                            "folder": "disc",
                            "accepts": "folder",
                            "contains": ["SOTN (USA).cue"]
                        }
                    }
                })),
                rl_only(json!({
                    "id": "plain",
                    "game": "Plain",
                    "origin": "n64",
                    "repo": "a/plain",
                    "boot": { "files": { "how": "folder", "folder": "roms", "accepts": "folder" } }
                }))
            ]
        })),
    );
    let skate = &entry(&c, "github:a/skate3recomp").needs[0];
    assert_match(
        skate,
        json!({
            "how": "folder",
            "folder": "game",
            "accepts": "folder",
            "formats": [],
            "intoFolder": true
        }),
    );
    assert!(skate
        .description
        .contains("extract a disc image first (with xdvdfs)"));
    assert_match(
        &entry(&c, "github:a/symphonyrecomp").needs[0],
        json!({ "accepts": "folder", "folder": "disc", "intoFolder": true }),
    );
    assert_eq!(entry(&c, "github:a/plain").needs[0].into_folder, None);
}

#[test]
fn names_titles_without_console_notes_keeps_years_and_demos_apart_joins_version_spellings() {
    let c = build_with(
        Some(Value::Null),
        Some(json!({
            "plans": {
                "github:a/goemon": win_plan("Castlevania (Nintendo 64)", "Nintendo 64"),
                "github:a/plat1": win_plan("Pokemon Platinum", "Nintendo DS"),
                "github:a/plat2": win_plan("Pokémon Platinum Version", "Nintendo DS"),
                "github:a/prey2006": win_plan("Prey (2006)", "PC (Windows)"),
                "github:a/prey": win_plan("Prey", "PC (Windows)"),
                "github:a/popdemo": win_plan("Prince of Persia: The Sands of Time (E3 2003 Xbox demo)", "Xbox"),
                "github:a/pop": win_plan("Prince of Persia: The Sands of Time", "Xbox"),
                "github:a/goldeneye": win_plan("GoldenEye 007", "Xbox 360")
            }
        })),
        Some(json!({
            "titles": [{ "id": "ge", "name": "GoldenEye 007 (XBLA)", "pick": "pc:ge", "pc": ["ge"] }],
            "apps": [rl_only(json!({ "id": "ge", "game": "GoldenEye 007", "origin": "x360", "repo": "a/goldeneye" }))]
        })),
    );
    let game_of = |key: &str| c.titles.get(key).map(|t| t.game.clone());
    assert_eq!(game_of("n64:castlevania").as_deref(), Some("Castlevania"));
    assert_eq!(
        game_of("xbox360:goldeneye007").as_deref(),
        Some("GoldenEye 007")
    );
    assert_eq!(
        sorted_title_entries(&c, "nds:pokemonplatinum"),
        Some(ids(&["github:a/plat1", "github:a/plat2"]))
    );
    assert_eq!(
        title_entries(&c, "pc:prey2006"),
        Some(ids(&["github:a/prey2006"]))
    );
    assert_eq!(title_entries(&c, "pc:prey"), Some(ids(&["github:a/prey"])));
    assert_eq!(
        title_entries(&c, "xbox:princeofpersiathesandsoftime"),
        Some(ids(&["github:a/pop"]))
    );
}

// --- catalog dates (the browser sorts) ---------------------------------------------------------------------------

#[test]
fn reads_list_dates_dropping_placeholders_and_junk() {
    assert_eq!(
        list_date(&json!("2026-10-26")).as_deref(),
        Some("2026-10-26T00:00:00.000Z")
    );
    assert_eq!(
        list_date(&json!("2026-11-13T09:05:51Z")).as_deref(),
        Some("2026-11-13T09:05:51.000Z")
    );
    assert_eq!(list_date(&json!("2020-01-01T00:00:00Z")), None);
    assert_eq!(list_date(&json!("soon")), None);
    assert_eq!(list_date(&Value::Null), None);
}

/// Not in the original: the other spellings `Date.parse` reads (each expectation is what Node gives).
#[test]
fn reads_free_form_list_dates_as_date_parse_does() {
    for (text, expected) in [
        ("Oct 1, 2026 12:00 UTC", "2026-10-01T12:00:00.000Z"),
        ("2026-10-1 12:00:00Z", "2026-10-01T12:00:00.000Z"),
        ("2026-02-31", "2026-03-03T00:00:00.000Z"),
    ] {
        assert_eq!(list_date(&json!(text)).as_deref(), Some(expected), "{text}");
    }
    // A month alone, in local time.
    assert!(list_date(&json!("October 2026")).is_some());
}

#[test]
fn takes_the_earliest_added_and_the_latest_updated_of_the_two_catalogs() {
    let mut finds = FINDS.clone();
    for g in finds["games"].as_array_mut().expect("games") {
        g["addedAt"] = json!("2026-10-29T22:10:09.499Z");
        g["updatedAt"] = json!("2026-10-29T20:11:10Z");
    }
    let c = build_with(Some(finds), Some(PLANS.clone()), Some(RL.clone()));
    let d = entry(&c, "github:twilitrealm/dusklight");
    assert_eq!(d.added_at.as_deref(), Some("2026-10-29T22:10:09.499Z"));
    assert_eq!(d.updated_at.as_deref(), Some("2026-10-29T20:11:10.000Z"));
    let mut rl = RL.clone();
    for a in rl["apps"].as_array_mut().expect("apps") {
        if a["id"] == "zelda64recomp" {
            a["added"] = json!("2020-01-01T00:00:00Z");
        }
    }
    let c = build_with(Some(FINDS.clone()), Some(PLANS.clone()), Some(rl));
    let z = entry(&c, "github:zelda64recomp/zelda64recomp");
    assert_eq!(z.added_at, None);
    assert_eq!(z.updated_at.as_deref(), Some("2025-08-27T00:00:00.000Z"));
}

// --- another region's name for the game (RecompLauncher's game record) -------------------------------------------

// Excerpt of the real pc-catalog.json (November 2026): the Xbox recompilation is listed under the European name,
// its game record (`about`, from IGDB) under the American one.
fn hp_app(over: Value) -> Value {
    rl_app(merge(
        json!({
            "id": "hp-ps-xbox-recomp",
            "name": "Harry Potter and the Philosopher's Stone (Xbox Recomp)",
            "game": "Harry Potter and the Philosopher's Stone",
            "origin": "xbox",
            "repo": "MiddleDucky/HP-PS-Xbox-Recomp",
            "version": "0.5.2",
            "assets": { "windows": "hp-ps-*-windows.zip" },
            "about": {
                "igdb": 117003,
                "name": "Harry Potter and the Sorcerer's Stone",
                "platforms": ["Xbox", "Nintendo GameCube", "PlayStation 2"]
            }
        }),
        over,
    ))
}

fn only(app: Value) -> RecompCatalog {
    build_with(None, None, Some(json!({ "apps": [app], "titles": [] })))
}

const HP_ID: &str = "github:middleducky/hp-ps-xbox-recomp";
const HP_KEY: &str = "xbox:harrypotterandthephilosophersstone";

fn aliases(c: &RecompCatalog, key: &str) -> Option<Vec<String>> {
    c.titles.get(key).and_then(|t| t.aliases.clone())
}

#[test]
fn keeps_the_other_name_on_the_entry_and_its_title() {
    let c = only(hp_app(json!({})));
    assert_eq!(
        entry(&c, HP_ID).game,
        "Harry Potter and the Philosopher's Stone"
    );
    assert_eq!(
        entry(&c, HP_ID).other_names,
        Some(ids(&["Harry Potter and the Sorcerer's Stone"]))
    );
    assert_eq!(
        aliases(&c, HP_KEY),
        Some(ids(&["Harry Potter and the Sorcerer's Stone"]))
    );
}

#[test]
fn has_none_when_the_record_names_the_game_the_same_way_or_names_no_game() {
    let same = only(hp_app(json!({
        "about": { "name": "Harry Potter and the Philosopher's Stone", "platforms": ["Xbox"] }
    })));
    assert_eq!(entry(&same, HP_ID).other_names, None);
    assert_eq!(aliases(&same, HP_KEY), None);
    // `about: undefined`: the app has no record.
    let mut no_record = hp_app(json!({}));
    no_record.as_object_mut().expect("an app").remove("about");
    assert_eq!(entry(&only(no_record), HP_ID).other_names, None);
}

#[test]
fn ignores_a_record_that_is_not_of_a_game_on_the_entrys_console() {
    // Real: "Pokemon Scarlet and Violet" (Switch) carries the record of "Tera" (PlayStation 4, PC, Xbox One).
    let c = only(hp_app(json!({
        "about": { "name": "Tera", "platforms": ["PlayStation 4", "Xbox One"] }
    })));
    assert_eq!(entry(&c, HP_ID).other_names, None);
    let c = only(hp_app(json!({ "about": { "name": "Tera" } })));
    assert_eq!(entry(&c, HP_ID).other_names, None);
}

#[test]
fn ignores_the_record_of_an_app_recomplauncher_does_not_place_on_that_console_and_of_a_multi_game_app(
) {
    // Real: "Sonic 1 Forever" (origin 'other', a mod of the 2013 port) carries the record of the Genesis game.
    let c = only(hp_app(json!({ "origin": "other" })));
    assert_eq!(entry(&c, HP_ID).other_names, None);
    // Real shape: one app of several games (its record is of only one of them).
    let multi = only(hp_app(json!({
        "games": [
            { "name": "Harry Potter and the Philosopher's Stone" },
            { "name": "Harry Potter and the Chamber of Secrets" }
        ]
    })));
    for e in multi.entries.values() {
        assert_eq!(e.other_names, None);
    }
    for title in multi.titles.values() {
        assert_eq!(title.aliases, None);
    }
}

#[test]
fn never_takes_one_for_a_pc_original() {
    // Real: "Prey (2006)" carries the record "Prey", which on PC is another game.
    let c = only(rl_app(json!({
        "id": "prey-2006",
        "name": "Prey 2006 port",
        "game": "Prey (2006)",
        "origin": "pc",
        "repo": "someone/prey2006",
        "assets": { "windows": "prey-*.zip" },
        "about": { "name": "Prey", "platforms": ["PC (Microsoft Windows)"] }
    })));
    assert_eq!(entry(&c, "github:someone/prey2006").other_names, None);
}

// --- buildCatalog: Xbox 360 user data (achievements) -------------------------------------------------------------

fn x360(app: Value) -> Value {
    rl_app(merge(
        json!({
            "origin": "x360",
            "size": "50 MB",
            "assets": { "windows": "game-*-windows.zip" },
            "tag": "v1.0.0",
            "released": "2026-10-01"
        }),
        app,
    ))
}

fn x360_catalog() -> RecompCatalog {
    build_with(
        Some(json!({ "games": [] })),
        Some(json!({})),
        Some(json!({
            "catalogVersion": 1,
            "platform": "pc",
            "apps": [
                x360(json!({
                    "id": "both-recomp",
                    "name": "Both Recomp",
                    "game": "Game One",
                    "repo": "dev/both-recomp",
                    "title_id": "4d5307e6",
                    "achievements_folder": "{game}\\userdata"
                })),
                x360(json!({
                    "id": "older-recomp",
                    "name": "Older Recomp",
                    "game": "Game Two",
                    "repo": "dev/older-recomp",
                    "achievements": { "title_id": "0x545107E0", "folder": "%LOCALAPPDATA%\\GameTwo\\user" }
                })),
                x360(json!({ "id": "plain-recomp", "name": "Plain", "game": "Game Three", "repo": "dev/plain-recomp" })),
                x360(json!({
                    "id": "bad-recomp",
                    "name": "Bad",
                    "game": "Game Four",
                    "repo": "dev/bad-recomp",
                    "title_id": "not-hex!",
                    "achievements_folder": "line one\nline two"
                })),
                x360(json!({
                    "id": "collection",
                    "name": "Collection",
                    "repo": "dev/collection",
                    "title_id": "11112222",
                    "games": [{ "name": "Part One" }, { "name": "Part Two" }]
                }))
            ]
        })),
    )
}

#[test]
fn carries_the_catalogs_title_id_and_user_data_folder_onto_the_entry() {
    let c = x360_catalog();
    assert_eq!(
        v(&entry(&c, "github:dev/both-recomp").rl),
        json!({
            "id": "both-recomp",
            "titleId": "4D5307E6",
            "achievementsFolder": "{game}\\userdata"
        })
    );
    assert_eq!(
        v(&entry(&c, "github:dev/older-recomp").rl),
        json!({
            "id": "older-recomp",
            "titleId": "545107E0",
            "achievementsFolder": "%LOCALAPPDATA%\\GameTwo\\user"
        })
    );
}

#[test]
fn leaves_them_out_when_the_catalog_has_none_or_none_that_is_usable_and_for_a_game_of_a_collection()
{
    let c = x360_catalog();
    assert_eq!(entry(&c, "github:dev/plain-recomp").rl, None);
    assert_eq!(entry(&c, "github:dev/bad-recomp").rl, None);
    let parts: Vec<&RecompEntry> = c
        .entries
        .values()
        .filter(|e| e.repo == "dev/collection")
        .collect();
    assert_eq!(parts.len(), 2);
    assert!(parts.iter().all(|e| e.rl.is_none()));
}

// --- rlGameContradicted ------------------------------------------------------------------------------------------

fn app_text<'a>(game: &'a str, name: Option<&'a str>, blurb: &'a str) -> Option<RlGameText<'a>> {
    Some(RlGameText {
        game: Some(game),
        name,
        blurb: Some(blurb),
        description: None,
    })
}

#[test]
fn prefers_decomp_buddys_game_when_recomplaunchers_is_plainly_another_game() {
    assert!(rl_game_contradicted(
        app_text(
            "NEO Scavenger",
            Some("NeoTS2"),
            "A new, open, 64-bit engine for The Sims 2."
        ),
        Some("The Sims 2 (NeoTS2)")
    ));
}

#[test]
fn never_for_two_spellings_of_one_game_a_text_about_its_own_game_or_a_project_named_as_the_game() {
    assert!(!rl_game_contradicted(
        app_text("Fallout 1", None, "Fallout, the 1997 game"),
        Some("Fallout")
    ));
    assert!(!rl_game_contradicted(
        app_text("Laserlords", None, "Laser Lords on PC"),
        Some("Laser Lords")
    ));
    assert!(!rl_game_contradicted(
        app_text(
            "Unreal / Unreal Tournament",
            None,
            "Surreal Engine runs Unreal"
        ),
        Some("Surreal Engine (Unreal Engine 1 reimplementation)")
    ));
    assert!(!rl_game_contradicted(
        app_text(
            "Diddy Kong Racing",
            Some("Golden Balloon"),
            "Golden Balloon, a kart racer port"
        ),
        Some("Golden Balloon")
    ));
}

// --- one console game spelled with and without its sequel number -------------------------------------------------

// Excerpts of the real catalogs (December 2026): RecompLauncher and plans.json name RAC-RS 2's game "Ratchet & Clank
// 2: Going Commando", decomp-buddy lists OpenRAC: Commando (only there) as "Ratchet & Clank: Going Commando".
fn ps2_plan(game: &str, asset: &str) -> Value {
    plan(json!({
        "game_title": game,
        "console": "Sony PlayStation 2",
        "build": {
            "method": "release",
            "release_asset": asset,
            "release_tag": "v0.1.0",
            "scanned": { "sha256": "a".repeat(64), "size": 1000 }
        },
        "game_files": [],
        "first_run": [],
        "notes": []
    }))
}

fn rac_finds() -> Value {
    json!({
        "games": [
            {
                "repo": "mikedesigns101-cell/OpenRAC-Commando",
                "title": "Ratchet & Clank: Going Commando (OpenRAC: Commando)",
                "console": "PlayStation 2"
            },
            {
                "repo": "AsobiCodes/rac-rs2",
                "title": "Ratchet & Clank: Going Commando (RAC-RS 2)",
                "console": "PlayStation 2"
            },
            { "repo": "AsobiCodes/rac-rs", "title": "Ratchet & Clank (rac-rs)", "console": "PlayStation 2" }
        ]
    })
}

fn rac_plans(extra: Value) -> Value {
    json!({
        "plans": merge(
            json!({
                "github:asobicodes/rac-rs2": ps2_plan("Ratchet & Clank 2: Going Commando", "rac-rs2-0.4.1.zip"),
                "github:mikedesigns101-cell/openrac-commando": ps2_plan("Ratchet & Clank: Going Commando", "OpenRAC.Commando.zip"),
                "github:asobicodes/rac-rs": ps2_plan("Ratchet & Clank", "rac-rs.zip")
            }),
            extra,
        )
    })
}

fn rac_rl() -> Value {
    json!({
        "apps": [
            rl_app(json!({
                "id": "rac-rs2",
                "name": "RAC-RS 2",
                "game": "Ratchet & Clank 2: Going Commando",
                "origin": "ps2",
                "repo": "AsobiCodes/rac-rs2",
                "assets": { "windows": "rac-rs2-*.zip" }
            }))
        ],
        "titles": []
    })
}

const RAC2: &str = "ps2:ratchetandclank2goingcommando";

#[test]
fn is_one_title_named_as_recomplauncher_names_it_findable_under_the_other_spelling() {
    let c = build_with(
        Some(rac_finds()),
        Some(rac_plans(json!({}))),
        Some(rac_rl()),
    );
    assert_eq!(
        entry(&c, "github:asobicodes/rac-rs2").game,
        "Ratchet & Clank 2: Going Commando"
    );
    assert_eq!(
        entry(&c, "github:mikedesigns101-cell/openrac-commando").game,
        "Ratchet & Clank: Going Commando"
    );
    let title = c.titles.get(RAC2);
    assert_eq!(
        title.map(|t| t.game.as_str()),
        Some("Ratchet & Clank 2: Going Commando")
    );
    assert_eq!(
        aliases(&c, RAC2),
        Some(ids(&["Ratchet & Clank: Going Commando"]))
    );
    assert_eq!(
        sorted_title_entries(&c, RAC2),
        Some(ids(&[
            "github:asobicodes/rac-rs2",
            "github:mikedesigns101-cell/openrac-commando",
        ]))
    );
    assert!(!c.titles.contains_key("ps2:ratchetandclankgoingcommando"));
    // The first game stays its own title.
    assert_eq!(
        title_entries(&c, "ps2:ratchetandclank"),
        Some(ids(&["github:asobicodes/rac-rs"]))
    );
}

#[test]
fn never_joins_two_different_numbers_or_a_name_without_a_subtitle() {
    let c = build_with(
        None,
        Some(rac_plans(json!({
            "github:someone/rac3": ps2_plan("Ratchet & Clank 3: Going Commando", "rac3.zip"),
            "github:someone/base2": ps2_plan("Some Game 2", "base2.zip"),
            "github:someone/base": ps2_plan("Some Game", "base.zip")
        }))),
        None,
    );
    assert!(c.titles.contains_key(RAC2));
    assert!(c.titles.contains_key("ps2:ratchetandclankgoingcommando"));
    assert!(c.titles.contains_key("ps2:ratchetandclank3goingcommando"));
    assert_eq!(aliases(&c, RAC2), None);
    assert!(c.titles.contains_key("ps2:somegame2"));
    assert!(c.titles.contains_key("ps2:somegame"));
}

#[test]
fn lists_the_other_spelling_as_an_alias_with_only_rac_rs_2_in_the_catalog() {
    let c = build_with(
        Some(json!({ "games": [rac_finds()["games"][1].clone()] })),
        Some(json!({
            "plans": {
                "github:asobicodes/rac-rs2": ps2_plan("Ratchet & Clank 2: Going Commando", "rac-rs2-0.4.1.zip")
            }
        })),
        Some(rac_rl()),
    );
    assert_eq!(
        entry(&c, "github:asobicodes/rac-rs2").other_names,
        Some(ids(&["Ratchet & Clank: Going Commando"]))
    );
    assert_eq!(
        aliases(&c, RAC2),
        Some(ids(&["Ratchet & Clank: Going Commando"]))
    );
}

#[test]
fn never_joins_on_the_shape_of_the_names_alone_a_series_can_share_a_subtitle() {
    // No recompilation is listed under both spellings: SOCOM and SOCOM II are two games.
    let c = build_with(
        None,
        Some(json!({
            "plans": {
                "github:someone/socom": ps2_plan("SOCOM: U.S. Navy SEALs", "socom.zip"),
                "github:someone/socom2": ps2_plan("SOCOM II: U.S. Navy SEALs", "socom2.zip")
            }
        })),
        None,
    );
    assert_eq!(c.titles.len(), 2);
    for t in c.titles.values() {
        assert_eq!(t.aliases, None);
    }
    // The same with RAC-RS 2 only in plans.json and RecompLauncher (no numberless spelling of it anywhere).
    let no_proof = build_with(None, Some(rac_plans(json!({}))), Some(rac_rl()));
    assert!(no_proof
        .titles
        .contains_key("ps2:ratchetandclankgoingcommando"));
    assert_eq!(aliases(&no_proof, RAC2), None);
}

#[test]
fn joins_only_the_proven_number_base_3_x_stays_its_own_title() {
    let c = build_with(
        Some(rac_finds()),
        Some(rac_plans(json!({
            "github:someone/rac3": ps2_plan("Ratchet & Clank 3: Going Commando", "rac3.zip")
        }))),
        Some(rac_rl()),
    );
    assert_eq!(
        sorted_title_entries(&c, RAC2),
        Some(ids(&[
            "github:asobicodes/rac-rs2",
            "github:mikedesigns101-cell/openrac-commando",
        ]))
    );
    assert_eq!(
        title_entries(&c, "ps2:ratchetandclank3goingcommando"),
        Some(ids(&["github:someone/rac3"]))
    );
}

#[test]
fn never_joins_pc_originals_a_store_tagline_is_shared_by_a_series() {
    let pc_plan = |game: &str, asset: &str| -> Value {
        plan(json!({
            "game_title": game,
            "console": "PC",
            "build": {
                "method": "release",
                "release_asset": asset,
                "release_tag": "v1",
                "scanned": { "sha256": "b".repeat(64), "size": 1000 }
            },
            "game_files": [],
            "first_run": [],
            "notes": []
        }))
    };
    let c = build_with(
        None,
        Some(json!({
            "plans": {
                "github:someone/fo1": pc_plan("Fallout: A Post Nuclear Role Playing Game", "fo1.zip"),
                "github:someone/fo2": pc_plan("Fallout 2: A Post Nuclear Role Playing Game", "fo2.zip")
            }
        })),
        None,
    );
    assert_eq!(c.titles.len(), 2);
}

// --- the console a recompilation's original is of ---

/// The console PlayOut gives a one-game project: RecompLauncher's origin, decomp-buddy's plan and its list.
fn console_of(origin: Option<&str>, plan_says: Option<&str>, list_says: Option<&str>) -> String {
    let repo = "someone/thegame";
    let finds = list_says.map(
        |console| json!({ "games": [{ "repo": repo, "title": "The Game", "console": console }] }),
    );
    let plans = plan_says.map(|console| {
        json!({ "plans": { format!("github:{repo}"): plan_with(
            json!({ "game_title": "The Game", "console": console, "build": { "method": "release", "release_asset": "thegame-win64.zip", "release_tag": "v1", "executable": "thegame.exe" } }), json!({})) } })
    });
    let rl = origin.map(|origin| {
        json!({ "apps": [rl_app(json!({
            "id": "thegame", "name": "The Game", "game": "The Game", "origin": origin, "repo": repo, "assets": { "windows": "thegame-*.zip" }
        }))] })
    });
    let c = build_with(finds, plans, rl);
    entry(&c, &format!("github:{repo}")).system_id.clone()
}

#[test]
fn a_recompilations_console_is_what_the_catalogs_agree_on() {
    // GoldenEye 007: Reloaded.
    assert_eq!(
        console_of(Some("x360"), Some("Xbox 360"), Some("Xbox 360")),
        "xbox360"
    );
    // RecompLauncher files Wii U games under 'wii'.
    assert_eq!(console_of(Some("wii"), Some("Wii U"), None), "wiiu");
    assert_eq!(console_of(Some("wii"), Some("Wii"), Some("Wii")), "wii");
    // Both of decomp-buddy's lists against it; one alone is not enough.
    assert_eq!(
        console_of(Some("xbox"), Some("Xbox 360"), Some("Xbox 360")),
        "xbox360"
    );
    assert_eq!(
        console_of(Some("xbox"), Some("Xbox"), Some("PlayStation 2")),
        "xbox"
    );
    assert_eq!(
        console_of(Some("ps2"), Some("Xbox"), Some("PlayStation 2")),
        "ps2"
    );
    assert_eq!(
        console_of(None, Some("Xbox"), Some("PlayStation 2")),
        "xbox"
    );
    // A project for both versions stays with RecompLauncher's.
    assert_eq!(
        console_of(
            Some("dc"),
            Some("Sega NAOMI / Dreamcast"),
            Some("Sega NAOMI")
        ),
        "dreamcast"
    );
}

#[test]
fn recomplaunchers_game_record_keeps_its_console_against_decomp_buddys_lists() {
    // Rekarina: Ocarina of Time for the Switch 2, a console decomp-buddy's lists call "Nintendo Switch".
    let of = |platforms: Value| {
        let repo = "someone/thegame";
        let console = "Nintendo Switch";
        let c = build_with(
            Some(json!({ "games": [{ "repo": repo, "title": "The Game", "console": console }] })),
            Some(json!({ "plans": { format!("github:{repo}"): plan_with(
                json!({ "game_title": "The Game", "console": console, "build": { "method": "release", "release_asset": "thegame-win64.zip", "release_tag": "v1", "executable": "thegame.exe" } }), json!({})) } })),
            Some(json!({ "apps": [rl_app(json!({
                "id": "thegame", "name": "The Game", "game": "The Game", "origin": "switch2",
                "repo": repo, "assets": { "windows": "thegame-*.zip" }, "about": { "name": "The Game", "platforms": platforms }
            }))] })),
        );
        entry(&c, &format!("github:{repo}")).system_id.clone()
    };
    assert_eq!(of(json!(["Nintendo Switch 2"])), "switch2");
    assert_eq!(of(json!(["Nintendo Switch"])), "switch");
    assert_eq!(of(json!([])), "switch");
}
