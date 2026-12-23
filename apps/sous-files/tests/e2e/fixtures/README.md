# Fixtures

Small images to test conversions with. All of them are drawn by a script for this
repository, and so are the ICC profiles in them.

Every image shows the same picture: four equal quarters, one color each. A picture that
is turned or mirrored wrongly has them in other places.

| Quarter      | Color (sRGB)               |
| ------------ | -------------------------- |
| Top left     | red, `200, 40, 40`         |
| Top right    | green, `40, 160, 60`       |
| Bottom left  | blue, `40, 70, 200`        |
| Bottom right | yellow, `230, 200, 40`     |

Lossy formats change these values by up to 3, and by more next to the edges.

- `orientation-6-gps.jpg`, shown as 240x320: stored as 320x240 with EXIF orientation 6. Its
  EXIF data also has a GPS position and the camera maker `SecretCam`. Made with ffmpeg, the
  EXIF data with Python.
- `display-p3.jpg`, 320x240: its ICC profile says that the values above are in Display P3.
  In sRGB they are about `217, 0, 23`, `0, 163, 40`, `29, 71, 208` and `235, 200, 0`. An
  output that has the values of the table and no profile has lost its colors. Made with
  ffmpeg, the profile with Python.
- `transparency.png`, 320x240: the bottom right quarter is half transparent (alpha 128), and
  a rectangle of a quarter of the width and height in the center is fully transparent. On
  white, the bottom right quarter is about `242, 227, 147`. Made with Python.
- `transparency.webp`, 320x240: the same picture, made with ffmpeg and libwebp.
- `opaque.avif`, 320x240: made with ffmpeg and libaom.
- `tiles-orientation-6.heic`, shown as 900x1300: six tiles of 512x512, cropped to 1300x900
  and turned by a rotation property. It has a GPS position and `SecretCam` in its EXIF data,
  and an ICC profile for sRGB. Made with ImageIO of macOS.
- `animation.gif`, 160x120: four frames of half a second. The first one is the picture, the
  others are dark gray, `40, 40, 40`. Made with ffmpeg.
