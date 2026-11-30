# test-images

Sample DICOM images used by benchmarks and manual checks.

These files exist so that binaries and benches can reference **relative** paths
inside the repository instead of absolute paths on a developer machine.

| File | Transfer syntax | Geometry | Source |
|:---|:---|:---|:---|
| `jpegls_4_80_776x776.dcm` | JPEG-LS Lossless (1.2.840.10008.1.2.4.80) | 776x776, 16-bit, MONOCHROME2 | synthetic test image |
| `jpeg_lossless_4_70_2586x2411.dcm` | JPEG Lossless SV1 (1.2.840.10008.1.2.4.70) | 2586x2411, 16-bit, MONOCHROME1 | anonymized |
| `jpeg_lossless_4_70_2149x1635.dcm` | JPEG Lossless SV1 (1.2.840.10008.1.2.4.70) | 2149x1635, 16-bit, MONOCHROME1 | anonymized |
| `jpeg_lossless_4_70_2320x1586.dcm` | JPEG Lossless SV1 (1.2.840.10008.1.2.4.70) | 2320x1586, 16-bit, MONOCHROME1 | anonymized |

## Anonymization

All patient-identifying attributes were removed or replaced with fixed stubs
(PS3.15 Basic Profile style): PatientName, PatientID, PatientBirthDate,
PatientAge, StudyID, study/series/acquisition/content dates and times,
InstitutionName, StationName, ReferringPhysicianName, AccessionNumber,
Study/SeriesDescription, and every private tag.

Only the compressed codestream and the geometry/photometric attributes are
preserved, because the codecs under test read exactly those. Pixel data is
byte-identical to the source image, so decoding results are unaffected.

## Maintenance

These are binary fixtures. Replacing one changes what a benchmark measures;
prefer adding a new file over editing an existing one.
