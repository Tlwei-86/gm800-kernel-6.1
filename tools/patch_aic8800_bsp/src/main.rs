use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

#[derive(Debug, PartialEq, Eq)]
enum PatchOutcome {
    Applied,
    AlreadyPatched,
}

fn patch_file_exact(
    path: &Path,
    old_patterns: &[&str],
    new_replacement: &str,
    already_marker: &str,
    desc: &str,
) -> Result<PatchOutcome, String> {
    if !path.is_file() {
        return Err(format!("Target file not found: {}", path.display()));
    }

    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    let uses_crlf = raw.contains("\r\n");
    let content = if uses_crlf {
        raw.replace("\r\n", "\n")
    } else {
        raw
    };

    if content.contains(already_marker) {
        println!("[=] Already patched: {desc} in {}", path.display());
        return Ok(PatchOutcome::AlreadyPatched);
    }

    let matched = old_patterns
        .iter()
        .copied()
        .find(|pat| content.contains(pat))
        .ok_or_else(|| {
            format!(
                "Target pattern not found for {desc} in {}!",
                path.display()
            )
        })?;

    let count = content.matches(matched).count();
    if count != 1 {
        return Err(format!(
            "Ambiguous pattern ({count} matches) for {desc} in {}!",
            path.display()
        ));
    }

    let patched = content.replacen(matched, new_replacement, 1);
    let output = if uses_crlf {
        patched.replace('\n', "\r\n")
    } else {
        patched
    };

    fs::write(path, output)
        .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;

    println!("[+] Applied: {desc} in {}", path.display());
    Ok(PatchOutcome::Applied)
}

fn find_bsp_dir(root: &Path) -> Result<PathBuf, String> {
    let preferred = root
        .join("drivers")
        .join("net")
        .join("wireless")
        .join("aic8800_sdio")
        .join("aic8800_bsp");
    if preferred.is_dir() {
        return Ok(preferred);
    }

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        let mut has_c = false;
        let mut has_h = false;
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                subdirs.push(p);
            } else if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if name == "aic_bsp_driver.c" {
                    has_c = true;
                } else if name == "aic_bsp_driver.h" {
                    has_h = true;
                }
            }
        }
        if has_c && has_h {
            return Ok(dir);
        }
        stack.extend(subdirs);
    }

    Err(format!(
        "Could not find aic8800_bsp directory under {}",
        root.display()
    ))
}

fn apply_all_patches(root: &Path) -> Result<(), String> {
    let bsp_dir = find_bsp_dir(root)?;
    let sdio_root = bsp_dir
        .parent()
        .ok_or_else(|| format!("Invalid bsp_dir without parent: {}", bsp_dir.display()))?;
    let fdrv_dir = sdio_root.join("aic8800_fdrv");

    let h_file = bsp_dir.join("aic_bsp_driver.h");
    let c_file = bsp_dir.join("aic_bsp_driver.c");
    let bsp_sdio_file = bsp_dir.join("aicsdio.c");
    let fdrv_sdio_file = fdrv_dir.join("aicwf_sdio.c");

    // 1. Expand struct aicbt_patch_info_t in aic_bsp_driver.h
    patch_file_exact(
        &h_file,
        &["uint32_t adid_flag;\n};"],
        "uint32_t adid_flag;\n\tuint32_t reserved[64]; /* GM800_STACK_GUARD: extended buffer to prevent stack canary overflow */\n};",
        "GM800_STACK_GUARD",
        "aicbt_patch_info_t buffer expansion",
    )?;

    // 2. Bounds-check aicbt_patch_info_unpack in aic_bsp_driver.c
    let old_unpack = concat!(
        "int aicbt_patch_info_unpack(struct aicbt_patch_info_t *patch_info, struct aicbt_patch_table *head_t)\n",
        "{\n",
        "    if (AICBT_PT_INF == head_t->type) {\n",
        "        patch_info->info_len = head_t->len;\n",
        "        if(patch_info->info_len == 0)\n",
        "            return 0;\n",
        "        memcpy(&patch_info->adid_addrinf, head_t->data, patch_info->info_len * sizeof(uint32_t) * 2);\n",
        "    }\n",
        "    return 0;\n",
        "}"
    );
    let new_unpack = concat!(
        "int aicbt_patch_info_unpack(struct aicbt_patch_info_t *patch_info, struct aicbt_patch_table *head_t)\n",
        "{\n",
        "    /* GM800_UNPACK_BOUNDS */\n",
        "    if (AICBT_PT_INF == head_t->type) {\n",
        "        size_t max_copy = sizeof(struct aicbt_patch_info_t) - offsetof(struct aicbt_patch_info_t, adid_addrinf);\n",
        "        size_t copy_len;\n",
        "        patch_info->info_len = head_t->len;\n",
        "        if(patch_info->info_len == 0)\n",
        "            return 0;\n",
        "        copy_len = head_t->len * sizeof(uint32_t) * 2;\n",
        "        if (copy_len > max_copy) {\n",
        "            printk(KERN_WARNING \"aicbt: patch table len %u exceeds info buf (%zu > %zu), capping\\n\",\n",
        "                   head_t->len, copy_len, max_copy);\n",
        "            copy_len = max_copy;\n",
        "        }\n",
        "        memcpy(&patch_info->adid_addrinf, head_t->data, copy_len);\n",
        "    }\n",
        "    return 0;\n",
        "}"
    );
    patch_file_exact(
        &c_file,
        &[old_unpack],
        new_unpack,
        "GM800_UNPACK_BOUNDS",
        "aicbt_patch_info_unpack bounds check",
    )?;

    // 3. Mask D80 chip_rev to lower 3 bits (0x47 -> 7 = CHIP_REV_U03)
    let old_rev_tab = concat!(
        "\telse if(sdiodev->chipid == PRODUCT_ID_AIC8800D80){\n\n",
        "\t\tif (rwnx_send_dbg_mem_read_req(sdiodev, mem_addr, &rd_mem_addr_cfm))\n",
        "\t\t\treturn -1;\n\n",
        "\t\taicbsp_info.chip_rev = (u8)(rd_mem_addr_cfm.memdata >> 16);"
    );
    let old_rev_spaces = concat!(
        "    else if(sdiodev->chipid == PRODUCT_ID_AIC8800D80){\n\n",
        "\t\tif (rwnx_send_dbg_mem_read_req(sdiodev, mem_addr, &rd_mem_addr_cfm))\n",
        "\t\t\treturn -1;\n\n",
        "\t\taicbsp_info.chip_rev = (u8)(rd_mem_addr_cfm.memdata >> 16);"
    );
    let new_rev = concat!(
        "    else if(sdiodev->chipid == PRODUCT_ID_AIC8800D80){\n\n",
        "\t\tif (rwnx_send_dbg_mem_read_req(sdiodev, mem_addr, &rd_mem_addr_cfm))\n",
        "\t\t\treturn -1;\n\n",
        "\t\taicbsp_info.chip_rev = (u8)((rd_mem_addr_cfm.memdata >> 16) & 0x07); /* GM800_D80_REV_MASK */"
    );
    patch_file_exact(
        &c_file,
        &[old_rev_tab, old_rev_spaces],
        new_rev,
        "GM800_D80_REV_MASK",
        "AIC8800D80 chip_rev & 0x07 mask",
    )?;

    // 4. Load fw_patch_8800d80_u02_ext0.bin @ reserved[3] (0x0020b43c) instead of overwriting main patch
    let old_ext0 = concat!(
        "\tif (rwnx_plat_bin_fw_upload_android(sdiodev, patch_info.addr_adid, aicbsp_firmware_list[aicbsp_info.cpmode].bt_adid))\n",
        "\t\treturn -1;\n",
        "\tif (rwnx_plat_bin_fw_upload_android(sdiodev, patch_info.addr_patch, aicbsp_firmware_list[aicbsp_info.cpmode].bt_patch))\n",
        "\t\treturn -1;\n",
        "\treturn 0;"
    );
    let new_ext0 = concat!(
        "\tif (rwnx_plat_bin_fw_upload_android(sdiodev, patch_info.addr_adid, aicbsp_firmware_list[aicbsp_info.cpmode].bt_adid))\n",
        "\t\treturn -1;\n",
        "\tif (rwnx_plat_bin_fw_upload_android(sdiodev, patch_info.addr_patch, aicbsp_firmware_list[aicbsp_info.cpmode].bt_patch))\n",
        "\t\treturn -1;\n",
        "\t/* GM800_D80_BT5_EXT0 */\n",
        "\tif (sdiodev->chipid == PRODUCT_ID_AIC8800D80 &&\n",
        "\t\t(aicbsp_info.chip_rev == CHIP_REV_U02 || aicbsp_info.chip_rev == CHIP_REV_U03)) {\n",
        "\t\tu32 ext0_addr = (patch_info.info_len >= 6 && patch_info.reserved[3]) ?\n",
        "\t\t\t\tpatch_info.reserved[3] : 0x0020b43c;\n",
        "\t\tif (rwnx_plat_bin_fw_upload_android(sdiodev, ext0_addr, \"fw_patch_8800d80_u02_ext0.bin\"))\n",
        "\t\t\treturn -1;\n",
        "\t}\n",
        "\treturn 0;"
    );
    patch_file_exact(
        &c_file,
        &[old_ext0],
        new_ext0,
        "GM800_D80_BT5_EXT0",
        "AIC8800D80 BT5 fw_patch_8800d80_u02_ext0.bin upload",
    )?;

    // 5. Force 50 MHz SDIO clock (FEATURE_SDIO_CLOCK) on D80 for 3.3V VCCIO3 stability
    let old_clk_tab = "\t}else if (aicbsp_sdiodev->chipid == PRODUCT_ID_AIC8800D80){\n        feature->sdio_clock = FEATURE_SDIO_CLOCK_V3;\n\t}";
    let old_clk_spaces = "    }else if (aicbsp_sdiodev->chipid == PRODUCT_ID_AIC8800D80){\n        feature->sdio_clock = FEATURE_SDIO_CLOCK_V3;\n\t}";
    let new_clk = "\t}else if (aicbsp_sdiodev->chipid == PRODUCT_ID_AIC8800D80){\n        feature->sdio_clock = FEATURE_SDIO_CLOCK; /* GM800_D80_50MHZ */\n\t}";
    patch_file_exact(
        &c_file,
        &[old_clk_tab, old_clk_spaces],
        new_clk,
        "GM800_D80_50MHZ",
        "AIC8800D80 50MHz FEATURE_SDIO_CLOCK",
    )?;

    // 6. Match any SDIO device ID in BSP so func1/func2 both bind reliably
    patch_file_exact(
        &bsp_sdio_file,
        &["{SDIO_DEVICE_CLASS(SDIO_CLASS_WLAN)},"],
        "{SDIO_DEVICE(SDIO_ANY_ID, SDIO_ANY_ID)}, /* GM800_SDIO_ANY_ID */",
        "GM800_SDIO_ANY_ID",
        "AIC8800 BSP SDIO_DEVICE(SDIO_ANY_ID, SDIO_ANY_ID)",
    )?;

    // 7. Keep aicwf_sdiov3_func_init for D80, but enforce 50 MHz clock cap in BOTH bsp and fdrv
    let old_bsp_sdiov3 = concat!(
        "#if 1//SDIO CLOCK SETTING\n",
        "\tif ((feature.sdio_clock > 0) && (host->ios.timing != MMC_TIMING_UHS_DDR50)) {\n",
        "\t\thost->ios.clock = feature.sdio_clock;\n",
        "\t\thost->ops->set_ios(host, &host->ios);\n",
        "\t\tsdio_dbg(\"Set SDIO Clock %d MHz\\n\", host->ios.clock/1000000);\n",
        "\t}\n",
        "#endif\n",
        "#endif\n",
        "\tsdio_release_host(sdiodev->func);"
    );
    let new_bsp_sdiov3 = concat!(
        "#if 1//SDIO CLOCK SETTING\n",
        "\tif ((feature.sdio_clock > 0) && (host->ios.timing != MMC_TIMING_UHS_DDR50)) {\n",
        "\t\thost->ios.clock = feature.sdio_clock;\n",
        "\t\thost->ops->set_ios(host, &host->ios);\n",
        "\t\tsdio_dbg(\"Set SDIO Clock %d MHz\\n\", host->ios.clock/1000000);\n",
        "\t}\n",
        "#endif\n",
        "#endif\n",
        "\t/* GM800_SDIOV3_CLK_CAP */\n",
        "\tif ((feature.sdio_clock > 0) && (host->ios.clock > feature.sdio_clock)) {\n",
        "\t\thost->ios.clock = feature.sdio_clock;\n",
        "\t\thost->ops->set_ios(host, &host->ios);\n",
        "\t\tsdio_dbg(\"Capped SDIO Clock %d MHz\\n\", host->ios.clock/1000000);\n",
        "\t}\n",
        "\tsdio_release_host(sdiodev->func);"
    );
    patch_file_exact(
        &bsp_sdio_file,
        &[old_bsp_sdiov3],
        new_bsp_sdiov3,
        "GM800_SDIOV3_CLK_CAP",
        "AIC8800 BSP aicwf_sdiov3_func_init 50MHz clock cap",
    )?;

    let old_fdrv_sdiov3 = concat!(
        "#if 1//SDIO CLOCK SETTING\n",
        "\tif ((feature.sdio_clock > 0) && (host->ios.timing != MMC_TIMING_UHS_DDR50)) {\n",
        "\t\thost->ios.clock = feature.sdio_clock;\n",
        "\t\thost->ops->set_ios(host, &host->ios);\n",
        "\t\tAICWFDBG(LOGINFO, \"Set SDIO Clock %d MHz\\n\", host->ios.clock/1000000);\n",
        "\t}\n",
        "#endif\n",
        "#endif\n",
        "\tsdio_release_host(sdiodev->func);"
    );
    let new_fdrv_sdiov3 = concat!(
        "#if 1//SDIO CLOCK SETTING\n",
        "\tif ((feature.sdio_clock > 0) && (host->ios.timing != MMC_TIMING_UHS_DDR50)) {\n",
        "\t\thost->ios.clock = feature.sdio_clock;\n",
        "\t\thost->ops->set_ios(host, &host->ios);\n",
        "\t\tAICWFDBG(LOGINFO, \"Set SDIO Clock %d MHz\\n\", host->ios.clock/1000000);\n",
        "\t}\n",
        "#endif\n",
        "#endif\n",
        "\t/* GM800_SDIOV3_CLK_CAP */\n",
        "\tif ((feature.sdio_clock > 0) && (host->ios.clock > feature.sdio_clock)) {\n",
        "\t\thost->ios.clock = feature.sdio_clock;\n",
        "\t\thost->ops->set_ios(host, &host->ios);\n",
        "\t\tAICWFDBG(LOGINFO, \"Capped SDIO Clock %d MHz\\n\", host->ios.clock/1000000);\n",
        "\t}\n",
        "\tsdio_release_host(sdiodev->func);"
    );
    patch_file_exact(
        &fdrv_sdio_file,
        &[old_fdrv_sdiov3],
        new_fdrv_sdiov3,
        "GM800_SDIOV3_CLK_CAP",
        "AIC8800 FDRV aicwf_sdiov3_func_init 50MHz clock cap",
    )?;

    Ok(())
}

fn main() {
    let root = env::args()
        .nth(1)
        .unwrap_or_else(|| "linux-src".to_string());
    match apply_all_patches(Path::new(&root)) {
        Ok(()) => {
            println!("[*] All AIC8800 BSP/FDRV hardware & security patches successfully deployed!");
        }
        Err(err) => {
            eprintln!("[-] Patching failed: {err}");
            process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_tree(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("patch_aic8800_test_{name}_{nanos}"));
        let bsp = dir.join("drivers/net/wireless/aic8800_sdio/aic8800_bsp");
        let fdrv = dir.join("drivers/net/wireless/aic8800_sdio/aic8800_fdrv");
        fs::create_dir_all(&bsp).unwrap();
        fs::create_dir_all(&fdrv).unwrap();

        fs::write(
            bsp.join("aic_bsp_driver.h"),
            "struct aicbt_patch_info_t {\n\tuint32_t adid_flag;\n};\n",
        )
        .unwrap();

        fs::write(
            bsp.join("aic_bsp_driver.c"),
            concat!(
                "int aicbt_patch_info_unpack(struct aicbt_patch_info_t *patch_info, struct aicbt_patch_table *head_t)\n",
                "{\n",
                "    if (AICBT_PT_INF == head_t->type) {\n",
                "        patch_info->info_len = head_t->len;\n",
                "        if(patch_info->info_len == 0)\n",
                "            return 0;\n",
                "        memcpy(&patch_info->adid_addrinf, head_t->data, patch_info->info_len * sizeof(uint32_t) * 2);\n",
                "    }\n",
                "    return 0;\n",
                "}\n",
                "int aicbt_patch_trap_data_load(void)\n{\n",
                "\tif (rwnx_plat_bin_fw_upload_android(sdiodev, patch_info.addr_adid, aicbsp_firmware_list[aicbsp_info.cpmode].bt_adid))\n",
                "\t\treturn -1;\n",
                "\tif (rwnx_plat_bin_fw_upload_android(sdiodev, patch_info.addr_patch, aicbsp_firmware_list[aicbsp_info.cpmode].bt_patch))\n",
                "\t\treturn -1;\n",
                "\treturn 0;\n",
                "}\n",
                "int aicbsp_system_config(void)\n{\n",
                "    else if(sdiodev->chipid == PRODUCT_ID_AIC8800D80){\n\n",
                "\t\tif (rwnx_send_dbg_mem_read_req(sdiodev, mem_addr, &rd_mem_addr_cfm))\n",
                "\t\t\treturn -1;\n\n",
                "\t\taicbsp_info.chip_rev = (u8)(rd_mem_addr_cfm.memdata >> 16);\n",
                "\t}\n",
                "}\n",
                "int aicbsp_get_feature(void)\n{\n",
                "\t}else if (aicbsp_sdiodev->chipid == PRODUCT_ID_AIC8800D80){\n",
                "        feature->sdio_clock = FEATURE_SDIO_CLOCK_V3;\n",
                "\t}\n",
                "}\n",
            ),
        )
        .unwrap();

        fs::write(
            bsp.join("aicsdio.c"),
            concat!(
                "static const struct sdio_device_id aicbsp_sdmmc_ids[] = {\n",
                "\t{SDIO_DEVICE_CLASS(SDIO_CLASS_WLAN)},\n",
                "\t{ },\n",
                "};\n",
                "int aicwf_sdiov3_func_init(struct aic_sdio_dev *sdiodev)\n{\n",
                "#if 0\n",
                "#if 1//SDIO CLOCK SETTING\n",
                "\tif ((feature.sdio_clock > 0) && (host->ios.timing != MMC_TIMING_UHS_DDR50)) {\n",
                "\t\thost->ios.clock = feature.sdio_clock;\n",
                "\t\thost->ops->set_ios(host, &host->ios);\n",
                "\t\tsdio_dbg(\"Set SDIO Clock %d MHz\\n\", host->ios.clock/1000000);\n",
                "\t}\n",
                "#endif\n",
                "#endif\n",
                "\tsdio_release_host(sdiodev->func);\n",
                "}\n",
            ),
        )
        .unwrap();

        fs::write(
            fdrv.join("aicwf_sdio.c"),
            concat!(
                "int aicwf_sdio_probe(void)\n{\n",
                "\tif (sdiodev->chipid != PRODUCT_ID_AIC8800D80) {\n",
                "\t\terr = aicwf_sdio_func_init(sdiodev);\n",
                "\t} else {\n",
                "\t\terr = aicwf_sdiov3_func_init(sdiodev);\n",
                "\t}\n",
                "}\n",
                "int aicwf_sdiov3_func_init(struct aic_sdio_dev *sdiodev)\n{\n",
                "#if 0\n",
                "#if 1//SDIO CLOCK SETTING\n",
                "\tif ((feature.sdio_clock > 0) && (host->ios.timing != MMC_TIMING_UHS_DDR50)) {\n",
                "\t\thost->ios.clock = feature.sdio_clock;\n",
                "\t\thost->ops->set_ios(host, &host->ios);\n",
                "\t\tAICWFDBG(LOGINFO, \"Set SDIO Clock %d MHz\\n\", host->ios.clock/1000000);\n",
                "\t}\n",
                "#endif\n",
                "#endif\n",
                "\tsdio_release_host(sdiodev->func);\n",
                "}\n",
            ),
        )
        .unwrap();

        dir
    }

    #[test]
    fn test_apply_and_idempotent() {
        let dir = make_temp_tree("apply_idempotent");
        apply_all_patches(&dir).expect("first patch run should succeed");

        let bsp = dir.join("drivers/net/wireless/aic8800_sdio/aic8800_bsp");
        let fdrv = dir.join("drivers/net/wireless/aic8800_sdio/aic8800_fdrv");

        let h = fs::read_to_string(bsp.join("aic_bsp_driver.h")).unwrap();
        let c = fs::read_to_string(bsp.join("aic_bsp_driver.c")).unwrap();
        let bs = fs::read_to_string(bsp.join("aicsdio.c")).unwrap();
        let fs_src = fs::read_to_string(fdrv.join("aicwf_sdio.c")).unwrap();

        assert!(h.contains("GM800_STACK_GUARD"));
        assert!(c.contains("GM800_UNPACK_BOUNDS"));
        assert!(c.contains("GM800_D80_REV_MASK"));
        assert!(c.contains("GM800_D80_BT5_EXT0"));
        assert!(c.contains("patch_info.reserved[3]"));
        assert!(c.contains("0x0020b43c"));
        assert!(c.contains("GM800_D80_50MHZ"));
        assert!(bs.contains("GM800_SDIO_ANY_ID"));
        assert!(bs.contains("GM800_SDIOV3_CLK_CAP"));
        assert!(fs_src.contains("GM800_SDIOV3_CLK_CAP"));
        assert!(fs_src.contains("err = aicwf_sdiov3_func_init(sdiodev);"));

        // Second run must succeed idempotently without duplicating markers
        apply_all_patches(&dir).expect("second patch run should be idempotent");
        let fs_src_2 = fs::read_to_string(fdrv.join("aicwf_sdio.c")).unwrap();
        assert_eq!(fs_src_2.matches("GM800_SDIOV3_CLK_CAP").count(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_missing_anchor_returns_err() {
        let dir = make_temp_tree("missing_anchor");
        let fdrv = dir.join("drivers/net/wireless/aic8800_sdio/aic8800_fdrv/aicwf_sdio.c");
        fs::write(&fdrv, "/* broken file without sdiov3_func_init */\n").unwrap();

        let err = apply_all_patches(&dir).unwrap_err();
        assert!(err.contains("Target pattern not found"), "unexpected err: {err}");

        let _ = fs::remove_dir_all(&dir);
    }
}
