# Test fixtures

- `iphone_grid_1024x768.heic`: an iPhone-style HEIC. It's tiled as a grid of 512×512 HEVC tiles,
  like real iPhone photos, and has an EXIF `DateTimeOriginal` of `2024:08:17 19:05:00`. It was
  made on macOS by adding EXIF to a 1024×768 JPEG and converting it with
  `sips -s format heic in.jpg --out iphone_grid_1024x768.heic`. Linux has no equivalent, so the
  file is committed.
- `iphone_gps_paris.heic`: an iPhone-style tiled HEIC (1024×768) whose EXIF GPS puts it at the
  Eiffel Tower (48.8584 N, 2.2945 E). It was made on macOS from the JPEG that
  `GPS_JPEG_OUT=paris.jpg cargo test write_gps_jpeg_for_fixture -- --ignored` writes:
  `sips -z 768 1024 paris.jpg --out big.jpg && sips -s format heic big.jpg --out iphone_gps_paris.heic`.
