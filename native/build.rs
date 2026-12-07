//! Embed the RustyNeko logo in Windows executables.
//!
//! The `.ico` carries 16 to 256 px variants so Explorer and the taskbar pick a
//! crisp size. Non-Windows hosts skip the resource step entirely.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=assets/rustyneko.ico");
    println!("cargo:rustc-env=RUSTYNEKO_BUILD_DATE={}", build_date_utc());

    #[cfg(target_os = "windows")]
    {
        let mut resource = winres::WindowsResource::new();
        resource.set_icon("assets/rustyneko.ico");
        resource.set("ProductName", "RustyNeko");
        resource.set("CompanyName", "Arlangue");
        resource.set("OriginalFilename", "RustyNeko-windows-x86_64.exe");
        resource.set(
            "FileDescription",
            "RustyNeko - native manga library and downloader",
        );
        resource.set("LegalCopyright", "Public domain (Unlicense)");
        resource
            .compile()
            .expect("failed to compile Windows resources");
    }
}

/// UTC calendar date and time of this build, without pulling a date crate into
/// the build script. `days` is the number of days since 1970-01-01.
fn build_date_utc() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    let day_seconds = seconds % 86_400;
    let hour = day_seconds / 3600;
    let minute = (day_seconds % 3600) / 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// Howard Hinnant's civil-from-days algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}
