# Fixtures

Small files to test conversions with. All of them are drawn or synthesized by a script for
this repository, and so are the ICC profiles in them.

## Images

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
- `changing-size.avif`, shown as 160x120: four pictures in the fragments of an MP4 file, whose
  header does not say how many there are, stored as 120x160 and turned by a display matrix. The
  second and the last are dark gray, `40, 40, 40`, and stored as 60x80. Made with ffmpeg and
  SVT-AV1.
- `tiles-orientation-6.heic`, shown as 900x1300: six tiles of 512x512, cropped to 1300x900
  and turned by a rotation property. It has a GPS position and `SecretCam` in its EXIF data,
  and an ICC profile for sRGB. Made with ImageIO of macOS.
- `animation.gif`, 160x120: four frames of half a second. The first one is the picture, the
  others are dark gray, `40, 40, 40`. Made with ffmpeg.

## Videos

The videos show the same picture as the images, after a fifth of a second of dark gray,
`40, 40, 40`. A poster that is dark gray was not taken at one tenth of the duration. They
last 2.5 seconds, and their only key frame is the first one. The sound is a sine of 440 Hz.
Made with ffmpeg and the encoders below. Some are different where it says so.

- `video.mp4`, 320x240, 30 frames per second: H.264 (libx264) and AAC in stereo.
- `rotated-hdr.mov`, shown as 240x320, 29.97 frames per second: like the video of an iPhone.
  HEVC with 10 bits (libx265), stored as 320x240 and turned by a display matrix, in BT.2020
  with HLG, which must come out as the colors above. AAC in mono, and a track with a time
  code. Its metadata has a location and the camera maker `SecretCam`.
- `no-duration.webm`, 320x240: like the recording of a browser. VP8 (libvpx) and Opus,
  written to a pipe, so that it has no duration and no index. Every seventh frame is missing,
  which leaves about 25.6 frames per second.
- `anamorphic.mkv`, shown as 320x240, 24 frames per second: H.264 (libx264), stored as
  240x240 with pixels of 4:3. E-AC-3 with 6 channels.
- `silent.mp4`, 320x240, 30 frames per second: AV1 (SVT-AV1) without any sound.
- `portrait.mp4`, 180x320, 10 frames per second: H.264 (libx264) and AAC in mono. It lasts 13
  seconds, which is more than two segments of a stream, and has no gray at the start.
- `early-end.mp4`, 320x240, 30 frames per second: H.264 (libx264) and AAC in mono. The picture
  ends after 0.2 seconds and has no gray, the sound after 20 seconds.
- `uneven.mp4`, 320x240: like the recording of a screen on which little happens. H.264 (libx264)
  and AAC in mono for 8 seconds. 39 of its 40 pictures are in the first 1.3 seconds, at uneven
  times about a thirtieth of a second apart, and the last one is at 7.9 seconds. The square in
  the middle is black and white in turn. There is no gray.
- `faster.mp4`, 320x240, H.264 (libx264) without any sound: like a slow video joined with a fast
  one. 25 frames per second for 7 seconds, and then 50 for 2 seconds. Its middle is like that of
  `uneven.mp4`, and there is no gray.
- `tv.mkv`: the streams of `video.mp4`, like the recording of a TV program. Its times start at
  5 seconds, and its duration counts from zero. Its default sound is MP2, which sous-files does
  not read, and its second one the AAC.

## Sound

The same sine for 2.5 seconds, made with ffmpeg.

- `cover-art.mp3`, 44.1 kHz, stereo: MP3 (LAME) with a JPEG image as cover art. Its title is
  `SecretTitle`.
- `sound.m4a`, 44.1 kHz, mono: AAC.
- `sound.opus`, 48 kHz, mono: Opus (libopus) in Ogg.
- `sound.flac`, 44.1 kHz, mono: FLAC with 16 bits.
- `sound.wav`, 11.025 kHz, mono: PCM with 16 bits.
