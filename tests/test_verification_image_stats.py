"""Tests for the deterministic image-statistics contract (issue #2261)."""

from __future__ import annotations

import pytest

from meshy_dcc_core import ImageStatsFlags
from meshy_dcc_core import classify_image_stats
from meshy_dcc_core import compute_image_stats
from meshy_dcc_core import decode_ppm


def _rgb(width: int, height: int, r: int, g: int, b: int) -> bytes:
    return bytes([r, g, b] * (width * height))


def _gray(width: int, height: int, value: int) -> bytes:
    return bytes([value] * (width * height))


def test_solid_white_is_flagged_as_white_and_blank() -> None:
    stats = compute_image_stats(8, 8, _rgb(8, 8, 255, 255, 255))
    flags = classify_image_stats(stats)

    assert stats.mean_luma == pytest.approx(1.0, abs=1e-6)
    assert stats.stddev_luma == pytest.approx(0.0, abs=1e-6)
    assert stats.uniformity == pytest.approx(1.0, abs=1e-6)
    assert flags.is_white is True
    assert flags.is_uniform is True
    assert flags.is_blank is True
    assert flags.is_near_black is False


def test_solid_black_is_flagged_as_near_black() -> None:
    stats = compute_image_stats(8, 8, _rgb(8, 8, 0, 0, 0))
    flags = classify_image_stats(stats)

    assert stats.mean_luma == pytest.approx(0.0, abs=1e-6)
    assert flags.is_near_black is True
    assert flags.is_blank is True


def test_mid_gray_low_contrast_is_linear_candidate() -> None:
    stats = compute_image_stats(8, 8, _rgb(8, 8, 128, 128, 128))
    flags = classify_image_stats(stats)

    assert stats.mean_luma == pytest.approx(128 / 255, abs=1e-6)
    assert flags.is_low_contrast is True
    assert flags.is_white is False
    assert flags.is_near_black is False
    assert flags.is_linear_candidate is True


def test_checkerboard_has_contrast_and_is_not_blank() -> None:
    pixels = bytearray()
    for y in range(8):
        for x in range(8):
            value = 255 if (x + y) % 2 == 0 else 0
            pixels += bytes([value, value, value])
    stats = compute_image_stats(8, 8, bytes(pixels))
    flags = classify_image_stats(stats)

    assert stats.stddev_luma > 0.2
    assert flags.is_blank is False
    assert flags.is_white is False
    assert flags.is_near_black is False


def test_gray_channel_mode_matches_rgb_for_gray_input() -> None:
    rgb = compute_image_stats(4, 4, _rgb(4, 4, 100, 100, 100))
    gray = compute_image_stats(4, 4, _gray(4, 4, 100), channels=1)

    assert rgb.mean_luma == pytest.approx(gray.mean_luma, abs=1e-6)
    assert rgb.uniformity == pytest.approx(gray.uniformity, abs=1e-6)


def test_histogram_has_requested_bins_and_sums_to_pixel_count() -> None:
    stats = compute_image_stats(8, 8, _rgb(8, 8, 10, 20, 30), bins=16)
    assert len(stats.histogram) == 16
    assert sum(stats.histogram) == 64


def test_rejects_inconsistent_buffer_length() -> None:
    with pytest.raises(ValueError, match="length"):
        compute_image_stats(8, 8, b"\x00" * 10, channels=3)
    with pytest.raises(ValueError, match="positive"):
        compute_image_stats(0, 8, b"", channels=3)
    with pytest.raises(ValueError, match="channels"):
        compute_image_stats(2, 2, b"\x00" * 16, channels=4)


def test_flags_to_dict_is_json_safe() -> None:
    flags = ImageStatsFlags(True, False, False, True, True, False)
    assert flags.to_dict()["is_white"] is True
    assert flags.to_dict()["is_blank"] is True


def test_decode_ppm_p6_binary_roundtrip() -> None:
    # 2x2 P6 PPM, solid red.
    payload = b"P6\n2 2\n255\n" + bytes([255, 0, 0] * 4)
    width, height, channels, pixels = decode_ppm(payload)
    assert (width, height, channels) == (2, 2, 3)
    assert pixels == bytes([255, 0, 0] * 4)


def test_decode_ppm_p5_binary_gray() -> None:
    payload = b"P5\n2 2\n255\n" + bytes([0, 128, 255, 64])
    width, height, channels, pixels = decode_ppm(payload)
    assert (width, height, channels) == (2, 2, 1)
    assert pixels == bytes([0, 128, 255, 64])


def test_decode_ppm_rejects_unsupported_magic() -> None:
    with pytest.raises(ValueError, match="P2/P3/P5/P6"):
        decode_ppm(b"XX\n2 2\n255\n" + bytes(12))


@pytest.mark.parametrize(("magic", "channels"), [(b"P5", 1), (b"P6", 3)])
@pytest.mark.parametrize("first", [0x09, 0x0A, 0x0D, 0x20])
@pytest.mark.parametrize("maxval", [255, 65535])
def test_decode_ppm_keeps_whitespace_valued_first_sample(magic, channels, first, maxval) -> None:
    # A dark first sample can equal a whitespace byte; it is pixel data, not header.
    raw = bytes([first]) * channels * (2 if maxval > 255 else 1)
    payload = magic + f"\n1 1\n{maxval}\n".encode("ascii") + raw
    assert decode_ppm(payload) == (1, 1, channels, bytes([first]) * channels)


@pytest.mark.parametrize(("magic", "channels"), [(b"P5", 1), (b"P6", 3)])
@pytest.mark.parametrize("separator", [b" ", b"\t", b"\r", b"\n"])
def test_decode_ppm_consumes_exactly_one_raster_separator(magic, channels, separator) -> None:
    # CR followed by an LF sample is one separator and one sample.
    raw = bytes([0x0A]) * channels
    payload = magic + b"\n1 1\n255" + separator + raw + b"trailing bytes"
    assert decode_ppm(payload) == (1, 1, channels, raw)


@pytest.mark.parametrize(("magic", "channels"), [(b"P5", 1), (b"P6", 3)])
@pytest.mark.parametrize(
    ("maxval", "raw", "expected"),
    [
        (1, b"\x00\x01\x01", b"\x00\xff\xff"),
        (15, b"\x00\x07\x0f", b"\x00\x77\xff"),
        (256, b"\x00\x00\x00\x80\x01\x00", b"\x00\x7f\xff"),
        (65535, b"\x01\x00\x01\x01\xff\xff", b"\x00\x01\xff"),
    ],
)
def test_decode_ppm_scales_binary_samples_to_8bit(magic, channels, maxval, raw, expected) -> None:
    # Two-byte samples are big-endian; every maxval other than 255 is rescaled.
    payload = magic + f"\n3 1\n{maxval}\n".encode("ascii") + raw * channels
    assert decode_ppm(payload) == (3, 1, channels, expected * channels)


@pytest.mark.parametrize(("magic", "channels"), [(b"P5", 1), (b"P6", 3)])
def test_decoded_16bit_white_is_not_classified_as_black(magic, channels) -> None:
    width, height, decoded_channels, pixels = decode_ppm(magic + b"\n1 1\n65535\n" + b"\xff\xff" * channels)
    flags = classify_image_stats(compute_image_stats(width, height, pixels, channels=decoded_channels))
    assert flags.is_white is True
    assert flags.is_near_black is False


@pytest.mark.parametrize("magic", [b"P5", b"P6"])
def test_decode_ppm_requires_a_raster_separator(magic) -> None:
    with pytest.raises(ValueError, match="whitespace"):
        decode_ppm(magic + b"\n1 1\n255")


@pytest.mark.parametrize(("magic", "channels"), [(b"P5", 1), (b"P6", 3)])
@pytest.mark.parametrize("maxval", [255, 65535])
def test_decode_ppm_rejects_a_crlf_header_instead_of_shifting_the_raster(magic, channels, maxval) -> None:
    sample = b"\xaa" * (2 if maxval > 255 else 1)
    header = magic + f"\r\n2 1\r\n{maxval}".encode("ascii")
    # A lone CR followed by LF-valued samples is valid and decodes as written.
    lf_raster = b"\x0a" * len(sample) * 2 * channels
    assert decode_ppm(header + b"\r" + lf_raster) == (2, 1, channels, b"\x0a" * 2 * channels)
    # CRLF leaves exactly one byte too many for the raster; never shift it.
    with pytest.raises(ValueError, match="CRLF"):
        decode_ppm(header + b"\r\n" + sample * 2 * channels)
