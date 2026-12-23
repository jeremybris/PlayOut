//! Port of `src/main/upgrades/gpu.test.ts`.

use playout_shared::upgrades::{GpuInfo, GpuInfoVendor};
use serde_json::{json, Value};

use super::gpu::{
    nvidia_driver_version, parse_video_controllers, primary_gpu, rtx_series_of, DetectedGpu,
    VIDEO_CONTROLLER_SCRIPT,
};

const GIB: u64 = 1024 * 1024 * 1024;

fn intel_b390() -> Value {
    json!({
        "Name": "Intel(R) Arc(TM) B390 GPU",
        "PNPDeviceID": "PCI\\VEN_8086&DEV_B080&SUBSYS_14B41043&REV_04\\3&11583659&0&10",
        "DriverVersion": "32.0.101.9150",
        "AdapterCompatibility": "Intel Corporation",
        "CurrentHorizontalResolution": 1920,
        "ConfigManagerErrorCode": 0,
        "DedicatedVideoMemory": "134217728",
        "LocationInfo": "PCI bus 0, device 2, function 0"
    })
}

fn rtx4070() -> Value {
    json!({
        "Name": "NVIDIA GeForce RTX 4070 Laptop GPU",
        "PNPDeviceID": "PCI\\VEN_10DE&DEV_2820&SUBSYS_00000000&REV_A1\\4&1",
        "DriverVersion": "31.0.15.6156",
        "AdapterCompatibility": "NVIDIA",
        "CurrentHorizontalResolution": null,
        "ConfigManagerErrorCode": 0,
        "DedicatedVideoMemory": "8585740288",
        "LocationInfo": "PCI bus 1, device 0, function 0"
    })
}

/// `{ ...row, [key]: value }`.
fn with(row: &Value, key: &str, value: impl Into<Value>) -> Value {
    let mut row = row.clone();
    row[key] = value.into();
    row
}

fn parse(value: Value) -> Vec<DetectedGpu> {
    parse_video_controllers(&value.to_string())
}

fn infos(gpus: &[DetectedGpu]) -> Vec<GpuInfo> {
    gpus.iter().map(|g| g.info.clone()).collect()
}

fn vendor_of(rows: Value) -> Option<GpuInfoVendor> {
    primary_gpu(&parse(rows)).map(|g| g.vendor)
}

fn gpu(
    vendor: GpuInfoVendor,
    name: &str,
    rtx_series: Option<i64>,
    driver: Option<&str>,
) -> GpuInfo {
    GpuInfo {
        vendor,
        name: name.to_string(),
        rtx_series,
        driver: driver.map(str::to_string),
    }
}

// parseVideoControllers

#[test]
fn reads_a_single_object_one_adapter_as_well_as_an_array() {
    let one = parse(intel_b390());
    assert_eq!(
        infos(&one),
        vec![gpu(
            GpuInfoVendor::Intel,
            "Intel(R) Arc(TM) B390 GPU",
            None,
            Some("32.0.101.9150")
        )]
    );
    assert_eq!(parse(json!([intel_b390(), rtx4070()])).len(), 2);
}

#[test]
fn converts_the_nvidia_driver_version_and_reads_the_rtx_series() {
    let gpus = parse(json!([rtx4070()]));
    assert_eq!(
        gpus[0].info,
        gpu(
            GpuInfoVendor::Nvidia,
            "NVIDIA GeForce RTX 4070 Laptop GPU",
            Some(40),
            Some("561.56")
        )
    );
}

#[test]
fn accepts_json_wrapped_in_a_json_string_a_runner_that_converts_output_to_json() {
    let twice = Value::String(json!([rtx4070()]).to_string()).to_string();
    assert_eq!(parse_video_controllers(&twice).len(), 1);
}

#[test]
fn skips_basic_virtual_non_pci_and_failed_adapters() {
    let rows = json!([
        with(&intel_b390(), "ConfigManagerErrorCode", 22),
        {
            "Name": "Microsoft Basic Display Adapter",
            "PNPDeviceID": "PCI\\VEN_1414&DEV_008C\\0",
            "ConfigManagerErrorCode": 0
        },
        {
            "Name": "Virtual Display Driver",
            "PNPDeviceID": "ROOT\\DISPLAY\\0000",
            "ConfigManagerErrorCode": 0
        },
        { "Name": "Parsec Virtual Display Adapter", "PNPDeviceID": "ROOT\\DISPLAY\\0001" }
    ]);
    assert_eq!(parse(rows), vec![]);
}

#[test]
fn gives_an_empty_list_for_unreadable_or_empty_output() {
    assert_eq!(parse_video_controllers(""), vec![]);
    assert_eq!(parse_video_controllers("not json"), vec![]);
    assert_eq!(parse_video_controllers("null"), vec![]);
    assert_eq!(parse_video_controllers("[]"), vec![]);
}

#[test]
fn reads_amd_vendor_ids_and_keeps_other_drivers_raw() {
    let gpus = parse(json!({
        "Name": "AMD Radeon RX 7800 XT",
        "PNPDeviceID": "PCI\\VEN_1002&DEV_747E\\0",
        "DriverVersion": "32.0.12011.1036"
    }));
    assert_eq!(
        gpus[0].info,
        gpu(
            GpuInfoVendor::Amd,
            "AMD Radeon RX 7800 XT",
            None,
            Some("32.0.12011.1036")
        )
    );
}

// primaryGpu

#[test]
fn picks_the_nvidia_card_over_the_built_in_graphics_driving_the_screen() {
    assert_eq!(
        vendor_of(json!([intel_b390(), rtx4070()])),
        Some(GpuInfoVendor::Nvidia)
    );
}

#[test]
fn picks_a_dedicated_amd_card_over_intel_built_in_graphics_by_memory() {
    let amd = json!({
        "Name": "AMD Radeon RX 6600M",
        "PNPDeviceID": "PCI\\VEN_1002&DEV_73FF\\0",
        "DedicatedVideoMemory": (8 * GIB).to_string()
    });
    let gpus = parse(json!([intel_b390(), amd]));
    assert_eq!(
        primary_gpu(&gpus).map(|g| g.name.as_str()),
        Some("AMD Radeon RX 6600M")
    );
}

#[test]
fn picks_a_discrete_intel_arc_card_over_amd_built_in_graphics_by_name_when_memory_is_unknown() {
    let apu = json!({ "Name": "AMD Radeon(TM) 780M", "PNPDeviceID": "PCI\\VEN_1002&DEV_15BF\\0" });
    let arc = json!({
        "Name": "Intel(R) Arc(TM) B580 Graphics",
        "PNPDeviceID": "PCI\\VEN_8086&DEV_E20B\\0"
    });
    assert_eq!(vendor_of(json!([apu, arc])), Some(GpuInfoVendor::Intel));
}

#[test]
fn prefers_amd_over_intel_among_built_in_graphics_then_the_one_driving_a_display() {
    let apu =
        json!({ "Name": "AMD Radeon(TM) Graphics", "PNPDeviceID": "PCI\\VEN_1002&DEV_1681\\0" });
    let igpu = with(&intel_b390(), "DedicatedVideoMemory", Value::Null);
    assert_eq!(vendor_of(json!([igpu, apu])), Some(GpuInfoVendor::Amd));
    let a = with(&apu, "CurrentHorizontalResolution", 0);
    let b = with(&apu, "CurrentHorizontalResolution", 2560);
    let gpus = parse(json!([a, b]));
    assert!(std::ptr::eq(primary_gpu(&gpus).unwrap(), &gpus[1].info));
}

#[test]
fn does_not_rank_a_ryzen_apu_with_a_large_bios_frame_buffer_above_the_nvidia_card() {
    let apu = json!({
        "Name": "AMD Radeon(TM) 780M Graphics",
        "PNPDeviceID": "PCI\\VEN_1002&DEV_15BF\\0",
        "CurrentHorizontalResolution": 2560,
        "DedicatedVideoMemory": (8 * GIB).to_string()
    });
    let nv = json!({
        "Name": "NVIDIA GeForce RTX 4050 Laptop GPU",
        "PNPDeviceID": "PCI\\VEN_10DE&DEV_28A1\\0",
        "DedicatedVideoMemory": (6 * GIB).to_string()
    });
    assert_eq!(
        primary_gpu(&parse(json!([apu, nv]))).and_then(|g| g.rtx_series),
        Some(40)
    );
    let no_row = with(&nv, "DedicatedVideoMemory", Value::Null);
    assert_eq!(vendor_of(json!([apu, no_row])), Some(GpuInfoVendor::Nvidia));
    let strix = with(&apu, "Name", "AMD Radeon(TM) 8060S Graphics");
    let uhd = json!({
        "Name": "Intel(R) UHD Graphics 770",
        "PNPDeviceID": "PCI\\VEN_8086&DEV_4680\\0",
        "DedicatedVideoMemory": (16 * GIB).to_string()
    });
    assert_eq!(
        vendor_of(json!([strix, no_row])),
        Some(GpuInfoVendor::Nvidia)
    );
    assert_eq!(vendor_of(json!([uhd, no_row])), Some(GpuInfoVendor::Nvidia));
}

fn mystery_9000() -> Value {
    json!({
        "Name": "AMD Radeon Mystery 9000",
        "PNPDeviceID": "PCI\\VEN_1002&DEV_7000\\0",
        "DedicatedVideoMemory": (12 * GIB).to_string()
    })
}

#[test]
fn ranks_an_unknown_amd_name_by_memory_but_below_a_card_known_by_name() {
    let unknown = mystery_9000();
    let uhd =
        json!({ "Name": "Intel(R) UHD Graphics", "PNPDeviceID": "PCI\\VEN_8086&DEV_9A49\\0" });
    let gtx =
        json!({ "Name": "NVIDIA GeForce GTX 1650", "PNPDeviceID": "PCI\\VEN_10DE&DEV_1F99\\0" });
    assert_eq!(vendor_of(json!([uhd, unknown])), Some(GpuInfoVendor::Amd));
    assert_eq!(
        vendor_of(json!([unknown, gtx])),
        Some(GpuInfoVendor::Nvidia)
    );
}

#[test]
fn knows_radeon_vii_and_rx_vega_cards_by_name_so_a_copied_list_still_ranks_them() {
    let vega = json!({ "Name": "Radeon RX Vega 64", "PNPDeviceID": "PCI\\VEN_1002&DEV_687F\\0" });
    let vii = json!({ "Name": "AMD Radeon VII", "PNPDeviceID": "PCI\\VEN_1002&DEV_66AF\\0" });
    let igpu = with(&intel_b390(), "Name", "Intel(R) UHD Graphics 630");
    for card in [vega, vii] {
        let copied = infos(&parse(json!([igpu, card])));
        assert_eq!(
            primary_gpu(&copied).map(|g| g.vendor),
            Some(GpuInfoVendor::Amd)
        );
    }
}

#[test]
fn loses_memory_display_and_slot_on_a_copied_list_pass_the_parsed_array_itself() {
    let unknown = mystery_9000();
    let arc_igpu = with(&intel_b390(), "Name", "Intel(R) Arc(TM) Pro Something");
    let gpus = parse(json!([arc_igpu, unknown]));
    assert_eq!(
        primary_gpu(&gpus).map(|g| g.vendor),
        Some(GpuInfoVendor::Amd)
    );
    // Plain GpuInfo values have no memory hint: both rank as built-in graphics and AMD wins on vendor alone.
    assert_eq!(
        primary_gpu(&infos(&gpus)).map(|g| g.vendor),
        Some(GpuInfoVendor::Amd)
    );
    let a = with(
        &with(&unknown, "Name", "AMD Radeon Mystery A"),
        "DedicatedVideoMemory",
        GIB.to_string(),
    );
    let pair = parse(json!([a, unknown]));
    assert!(std::ptr::eq(primary_gpu(&pair).unwrap(), &pair[1].info));
    let copied: Vec<GpuInfo> =
        serde_json::from_str(&serde_json::to_string(&infos(&pair)).unwrap()).unwrap();
    assert_eq!(
        primary_gpu(&copied).map(|g| g.name.as_str()),
        Some("AMD Radeon Mystery A")
    );
}

#[test]
fn works_on_gpu_info_objects_it_did_not_parse_and_gives_null_for_none() {
    assert!(primary_gpu::<GpuInfo>(&[]).is_none());
    let intel = gpu(GpuInfoVendor::Intel, "Intel(R) UHD Graphics", None, None);
    let nv = gpu(GpuInfoVendor::Nvidia, "NVIDIA GeForce GTX 1650", None, None);
    let gpus = [intel, nv];
    assert!(std::ptr::eq(primary_gpu(&gpus).unwrap(), &gpus[1]));
}

// nvidiaDriverVersion

#[test]
fn converts_windows_driver_versions() {
    let of = |v: &str| nvidia_driver_version(v).unwrap_or_default();
    assert_eq!(of("31.0.15.6156"), "561.56");
    assert_eq!(of("32.0.15.7680"), "576.80");
    assert_eq!(of("30.0.14.7212"), "472.12");
    assert_eq!(of("31.0.15.560"), "505.60");
}

#[test]
fn gives_null_for_anything_else() {
    assert_eq!(nvidia_driver_version(""), None);
    assert_eq!(nvidia_driver_version("561.56"), None);
    assert_eq!(nvidia_driver_version("31.0.x.6156"), None);
}

// rtxSeriesOf

#[test]
fn rtx_series_of_each_name() {
    for (name, series) in [
        ("NVIDIA GeForce RTX 2060", Some(20)),
        ("NVIDIA GeForce RTX 3080 Ti", Some(30)),
        ("NVIDIA GeForce RTX 4070 Laptop GPU", Some(40)),
        ("NVIDIA GeForce RTX 5090", Some(50)),
        ("NVIDIA TITAN RTX", Some(20)),
        ("Quadro RTX 4000", Some(20)),
        ("NVIDIA RTX A4000", Some(30)),
        ("NVIDIA RTX 2000 Ada Generation", Some(40)),
        (
            "NVIDIA RTX PRO 6000 Blackwell Workstation Edition",
            Some(50),
        ),
        ("NVIDIA GeForce GTX 1660 SUPER", None),
        ("NVIDIA GeForce MX450", None),
        ("NVIDIA GeForce RTX 6090", None),
    ] {
        assert_eq!(rtx_series_of(name), series, "{name}");
    }
}

// VIDEO_CONTROLLER_SCRIPT

#[test]
fn prints_a_json_array_of_the_fields_parse_video_controllers_reads() {
    assert!(VIDEO_CONTROLLER_SCRIPT.contains("Win32_VideoController"));
    assert!(VIDEO_CONTROLLER_SCRIPT.contains("ConvertTo-Json -InputObject $out"));
    for field in [
        "PNPDeviceID",
        "DriverVersion",
        "DedicatedVideoMemory",
        "LocationInfo",
    ] {
        assert!(VIDEO_CONTROLLER_SCRIPT.contains(field), "{field}");
    }
}
