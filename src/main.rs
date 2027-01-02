#![forbid(unsafe_code)]

//! SigmaOS-parted — partition table tool for disk image files.
//!
//! Commands:
//!   print <image>                    Show the MBR partition table
//!   mklabel <image> mbr              Initialize an MBR partition table
//!   mkpart <image> <type> <start> <sectors> [boot]
//!                                    Add a primary partition (first free slot)
//!   rm <image> <slot>                Remove partition slot 1-4
//!   flag <image> <slot> boot|clear    Set or clear the bootable flag
//!
//! Operates on regular files only — no block-device access.

use std::path::Path;
use std::process::ExitCode;

use sigmaos_parted::mbr::{self, MbrEntry, MbrTable};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("parted: {msg}");
    ExitCode::FAILURE
}

fn usage() -> ! {
    eprintln!(
        "usage: parted <command>\n\
         \n\
         commands:\n\
         \x20 print <image>\n\
         \x20 mklabel <image> mbr\n\
         \x20 mkpart <image> <type-hex> <start-lba> <sector-count> [boot]\n\
         \x20 rm <image> <slot 1-4>\n\
         \x20 flag <image> <slot 1-4> boot|clear"
    );
    std::process::exit(2);
}

fn parse_u32(s: &str, what: &str) -> Result<u32, String> {
    s.parse::<u32>().map_err(|_| format!("invalid {what}: {s}"))
}

fn parse_type(s: &str) -> Result<u8, String> {
    let t = s.strip_prefix("0x").unwrap_or(s);
    u8::from_str_radix(t, 16).map_err(|_| format!("invalid partition type: {s}"))
}

fn load_table(path: &Path) -> Result<MbrTable, String> {
    mbr::read(path).map_err(|e| e.to_string())
}

fn save_table(path: &Path, table: &MbrTable) -> Result<(), String> {
    mbr::write(path, table).map_err(|e| e.to_string())
}

fn print_table(path: &Path, table: &MbrTable) -> Result<(), String> {
    println!("Disk: {}", path.display());
    if table.gpt_protective {
        println!("Partition table: protective MBR (GPT disk)");
    } else {
        println!("Partition table: MBR (msdos)");
    }
    let mut any = false;
    for (i, e) in table.entries.iter().enumerate() {
        if e.part_type == 0 {
            continue;
        }
        any = true;
        println!(
            "  {}{:<10} type={:#04x} ({:<15}) start={} sectors={} end={}",
            if e.bootable { "*" } else { " " },
            format!("{}:", i + 1),
            e.part_type,
            e.type_name(),
            e.start_lba,
            e.sector_count,
            e.start_lba as u64 + e.sector_count as u64 - 1,
        );
    }
    if !any {
        println!("  (no partitions)");
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
    }
    let result: Result<(), String> = (|| {
        let cmd = args[0].as_str();
        match cmd {
            "print" => {
                let path = args.get(1).ok_or("print requires <image>")?;
                let table = load_table(Path::new(path))?;
                print_table(Path::new(path), &table)?;
            }
            "mklabel" => {
                let path = args.get(1).ok_or("mklabel requires <image>")?;
                let label = args.get(2).map(String::as_str).unwrap_or("");
                if label != "mbr" {
                    return Err(format!("unsupported label type: {label} (only mbr)"));
                }
                let table = MbrTable {
                    entries: vec![],
                    gpt_protective: false,
                };
                save_table(Path::new(path), &table)?;
                println!("Initialized MBR partition table on {}", path);
            }
            "mkpart" => {
                let path = args.get(1).ok_or("mkpart requires <image>")?;
                let ptype = parse_type(args.get(2).ok_or("mkpart requires <type-hex>")?)?;
                let start = parse_u32(
                    args.get(3).ok_or("mkpart requires <start-lba>")?,
                    "start lba",
                )?;
                let count = parse_u32(
                    args.get(4).ok_or("mkpart requires <sector-count>")?,
                    "sector count",
                )?;
                if count == 0 {
                    return Err("sector count must be non-zero".into());
                }
                let bootable = args.get(5).map(String::as_str) == Some("boot");
                let path = Path::new(path);
                let mut table = load_table(path)?;
                let Some(slot) = table.entries.iter().position(|e| e.part_type == 0) else {
                    return Err("all 4 MBR slots are in use".into());
                };
                table.entries[slot] = MbrEntry {
                    bootable,
                    part_type: ptype,
                    start_lba: start,
                    sector_count: count,
                };
                save_table(path, &table)?;
                println!("Created partition type {ptype:#04x} start={start} sectors={count}");
            }
            "rm" => {
                let path = args.get(1).ok_or("rm requires <image>")?;
                let slot = parse_u32(args.get(2).ok_or("rm requires <slot>")?, "slot")?;
                if !(1..=4).contains(&slot) {
                    return Err("slot must be 1-4".into());
                }
                let path = Path::new(path);
                let mut table = load_table(path)?;
                while table.entries.len() < 4 {
                    table.entries.push(MbrEntry {
                        bootable: false,
                        part_type: 0,
                        start_lba: 0,
                        sector_count: 0,
                    });
                }
                let idx = (slot - 1) as usize;
                if table.entries[idx].part_type == 0 {
                    return Err(format!("slot {slot} is already empty"));
                }
                table.entries[idx] = MbrEntry {
                    bootable: false,
                    part_type: 0,
                    start_lba: 0,
                    sector_count: 0,
                };
                save_table(path, &table)?;
                println!("Removed partition slot {slot}");
            }
            "flag" => {
                let path = args.get(1).ok_or("flag requires <image>")?;
                let slot = parse_u32(args.get(2).ok_or("flag requires <slot>")?, "slot")?;
                let action = args.get(3).map(String::as_str).unwrap_or("");
                if !(1..=4).contains(&slot) {
                    return Err("slot must be 1-4".into());
                }
                let path = Path::new(path);
                let mut table = load_table(path)?;
                while table.entries.len() < 4 {
                    table.entries.push(MbrEntry {
                        bootable: false,
                        part_type: 0,
                        start_lba: 0,
                        sector_count: 0,
                    });
                }
                let e = &mut table.entries[(slot - 1) as usize];
                if e.part_type == 0 {
                    return Err(format!("slot {slot} is empty"));
                }
                match action {
                    "boot" => e.bootable = true,
                    "clear" => e.bootable = false,
                    _ => return Err(format!("unknown flag action: {action}")),
                }
                let bootable = e.bootable;
                save_table(path, &table)?;
                println!("Slot {slot} bootable = {bootable}");
            }
            _ => return Err(format!("unknown command: {cmd}")),
        }
        Ok(())
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}
