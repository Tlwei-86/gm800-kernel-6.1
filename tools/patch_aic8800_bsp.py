#!/usr/bin/env python3
"""
Patch AIC8800 BSP Driver against Stack Smashing Panic
------------------------------------------------------
Bug: In aic8800_bsp, struct aicbt_patch_info_t has only 32 bytes of storage for
firmware patch tables. When firmware returns >4 entries, aicbt_patch_info_unpack
blindly copies memory, overflowing the stack buffer and destroying the stack canary
([SP + 0x28]), causing:
  "Kernel panic - not syncing: stack-protector: Kernel stack is corrupted in: aicbt_patch_trap_data_load"

Fix:
1. In aic_bsp_driver.h: Add uint32_t reserved[64] (256 bytes extra capacity) to struct aicbt_patch_info_t.
2. In aic_bsp_driver.c: Enforce bounds checking with max_copy in aicbt_patch_info_unpack.
"""

import os
import sys

def patch_file(path, old_pattern, new_replacement, desc):
    if not os.path.exists(path):
        print(f"[-] Target file not found: {path}")
        return False
    
    with open(path, "r", encoding="utf-8", errors="ignore") as f:
        content = f.read()
    
    if new_replacement.strip() in content:
        print(f"[+] Already patched: {desc} in {path}")
        return True
    
    if old_pattern not in content:
        print(f"[-] Target pattern not found for {desc} in {path}!")
        return False
    
    new_content = content.replace(old_pattern, new_replacement, 1)
    with open(path, "w", encoding="utf-8") as f:
        f.write(new_content)
    
    print(f"[+] Successfully applied patch: {desc} in {path}")
    return True

def main():
    root = sys.argv[1] if len(sys.argv) > 1 else "linux-src"
    
    bsp_dir = os.path.join(root, "drivers", "net", "wireless", "aic8800_sdio", "aic8800_bsp")
    if not os.path.exists(bsp_dir):
        # Fallback search
        candidate = None
        for dirpath, _, filenames in os.walk(root):
            if "aic_bsp_driver.c" in filenames and "aic_bsp_driver.h" in filenames:
                candidate = dirpath
                break
        if candidate:
            bsp_dir = candidate
        else:
            print(f"[-] Could not find aic8800_bsp directory under {root}")
            sys.exit(1)
    
    h_file = os.path.join(bsp_dir, "aic_bsp_driver.h")
    c_file = os.path.join(bsp_dir, "aic_bsp_driver.c")
    
    # 1. Header patch
    old_h = "uint32_t adid_flag;\n};"
    new_h = "uint32_t adid_flag;\n\tuint32_t reserved[64]; /* Extended buffer to prevent stack canary overflow */\n};"
    
    ok_h = patch_file(h_file, old_h, new_h, "aicbt_patch_info_t buffer expansion")
    
    # 2. C source patch
    old_c = """int aicbt_patch_info_unpack(struct aicbt_patch_info_t *patch_info, struct aicbt_patch_table *head_t)
{
    if (AICBT_PT_INF == head_t->type) {
        patch_info->info_len = head_t->len;
        if(patch_info->info_len == 0)
            return 0;
        memcpy(&patch_info->adid_addrinf, head_t->data, patch_info->info_len * sizeof(uint32_t) * 2);
    }
    return 0;
}"""

    new_c = """int aicbt_patch_info_unpack(struct aicbt_patch_info_t *patch_info, struct aicbt_patch_table *head_t)
{
    if (AICBT_PT_INF == head_t->type) {
        size_t max_copy = sizeof(struct aicbt_patch_info_t) - offsetof(struct aicbt_patch_info_t, adid_addrinf);
        size_t copy_len;
        patch_info->info_len = head_t->len;
        if(patch_info->info_len == 0)
            return 0;
        copy_len = head_t->len * sizeof(uint32_t) * 2;
        if (copy_len > max_copy) {
            printk(KERN_WARNING "aicbt: patch table len %u exceeds info buf (%zu > %zu), capping\\n",
                   head_t->len, copy_len, max_copy);
            copy_len = max_copy;
        }
        memcpy(&patch_info->adid_addrinf, head_t->data, copy_len);
    }
    return 0;
}"""

    ok_c = patch_file(c_file, old_c, new_c, "aicbt_patch_info_unpack bounds check")

    # 3. Mask D80 chip_rev to lower 3 bits (0x47 -> 7 = CHIP_REV_U03)
    old_rev = """\telse if(sdiodev->chipid == PRODUCT_ID_AIC8800D80){

\t\tif (rwnx_send_dbg_mem_read_req(sdiodev, mem_addr, &rd_mem_addr_cfm))
\t\t\treturn -1;

\t\taicbsp_info.chip_rev = (u8)(rd_mem_addr_cfm.memdata >> 16);"""
    old_rev_alt = """    else if(sdiodev->chipid == PRODUCT_ID_AIC8800D80){

\t\tif (rwnx_send_dbg_mem_read_req(sdiodev, mem_addr, &rd_mem_addr_cfm))
\t\t\treturn -1;

\t\taicbsp_info.chip_rev = (u8)(rd_mem_addr_cfm.memdata >> 16);"""
    with open(c_file, "r", encoding="utf-8", errors="ignore") as f:
        c_content = f.read()
    if old_rev_alt in c_content and old_rev not in c_content:
        old_rev = old_rev_alt
    new_rev = old_rev.replace("(u8)(rd_mem_addr_cfm.memdata >> 16);", "(u8)((rd_mem_addr_cfm.memdata >> 16) & 0x07);")
    ok_rev = patch_file(c_file, old_rev, new_rev, "AIC8800D80 chip_rev & 0x07 mask")

    # 4. Load fw_patch_8800d80_u02_ext0.bin @ FW_RAM_PATCH_BASE_ADDR_8800D80_U02 for BT 5.0
    old_ext0 = """\tif (rwnx_plat_bin_fw_upload_android(sdiodev, patch_info.addr_adid, aicbsp_firmware_list[aicbsp_info.cpmode].bt_adid))
\t\treturn -1;
\tif (rwnx_plat_bin_fw_upload_android(sdiodev, patch_info.addr_patch, aicbsp_firmware_list[aicbsp_info.cpmode].bt_patch))
\t\treturn -1;
\treturn 0;"""
    new_ext0 = """\tif (rwnx_plat_bin_fw_upload_android(sdiodev, patch_info.addr_adid, aicbsp_firmware_list[aicbsp_info.cpmode].bt_adid))
\t\treturn -1;
\tif (rwnx_plat_bin_fw_upload_android(sdiodev, patch_info.addr_patch, aicbsp_firmware_list[aicbsp_info.cpmode].bt_patch))
\t\treturn -1;
\tif (sdiodev->chipid == PRODUCT_ID_AIC8800D80 &&
\t\t(aicbsp_info.chip_rev == CHIP_REV_U02 || aicbsp_info.chip_rev == CHIP_REV_U03)) {
\t\tif (rwnx_plat_bin_fw_upload_android(sdiodev, FW_RAM_PATCH_BASE_ADDR_8800D80_U02, "fw_patch_8800d80_u02_ext0.bin"))
\t\t\treturn -1;
\t}
\treturn 0;"""
    ok_ext0 = patch_file(c_file, old_ext0, new_ext0, "AIC8800D80 BT5 fw_patch_8800d80_u02_ext0.bin upload")

    # 5. Force 50 MHz SDIO clock (FEATURE_SDIO_CLOCK) on D80 for 3.3V VCCIO3 stability
    old_clk = """\t}else if (aicbsp_sdiodev->chipid == PRODUCT_ID_AIC8800D80){
        feature->sdio_clock = FEATURE_SDIO_CLOCK_V3;
\t}"""
    new_clk = """\t}else if (aicbsp_sdiodev->chipid == PRODUCT_ID_AIC8800D80){
        feature->sdio_clock = FEATURE_SDIO_CLOCK;
\t}"""
    ok_clk = patch_file(c_file, old_clk, new_clk, "AIC8800D80 50MHz FEATURE_SDIO_CLOCK")

    # 6. Match any SDIO device ID & use 3.3V SDIO v2 aicwf_sdio_func_init
    bsp_sdio_file = os.path.join(bsp_dir, "aicsdio.c")
    ok_sdio_id = patch_file(
        bsp_sdio_file,
        "{SDIO_DEVICE_CLASS(SDIO_CLASS_WLAN)},",
        "{SDIO_DEVICE(SDIO_ANY_ID, SDIO_ANY_ID)},",
        "AIC8800 BSP SDIO_DEVICE(SDIO_ANY_ID, SDIO_ANY_ID)",
    )

    fdrv_c_file = os.path.join(os.path.dirname(bsp_dir), "aic8800_fdrv", "aicwf_sdio.c")
    ok_fdrv_init = patch_file(
        fdrv_c_file,
        "err = aicwf_sdiov3_func_init(sdiodev);",
        "err = aicwf_sdio_func_init(sdiodev);",
        "AIC8800 FDRV 3.3V aicwf_sdio_func_init",
    )

    if ok_h and ok_c and ok_rev and ok_ext0 and ok_clk and ok_sdio_id and ok_fdrv_init:
        print("[*] All AIC8800 BSP/FDRV hardware & security patches successfully deployed!")
        sys.exit(0)
    else:
        print("[-] Patching failed!")
        sys.exit(1)

if __name__ == "__main__":
    main()
