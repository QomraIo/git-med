use std::io;
use std::path::Path;

/// Validate an atomic `*.ome.zarr/` or `*.zarr/` directory on disk.
pub fn validate_ome_zarr_dir(dir_path: &Path) -> io::Result<()> {
    if !dir_path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("'{}' is not a directory", dir_path.display()),
        ));
    }
    let has_v2 = dir_path.join(".zgroup").is_file();
    let has_v3 = dir_path.join("zarr.json").is_file();
    if !has_v2 && !has_v3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Zarr store '{}' missing required '.zgroup' (v2) or 'zarr.json' (v3) root marker",
                dir_path.display()
            ),
        ));
    }
    if has_v2 {
        let bytes = std::fs::read(dir_path.join(".zgroup"))?;
        serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid .zgroup JSON: {e}"),
            )
        })?;
        let zattrs = dir_path.join(".zattrs");
        if zattrs.is_file() {
            let abytes = std::fs::read(&zattrs)?;
            serde_json::from_slice::<serde_json::Value>(&abytes).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid .zattrs JSON: {e}"),
                )
            })?;
        }
    }
    if has_v3 {
        let bytes = std::fs::read(dir_path.join("zarr.json"))?;
        serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid zarr.json: {e}"),
            )
        })?;
    }
    Ok(())
}
