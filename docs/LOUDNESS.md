# Playing songs at a similar volume

Some songs are mastered much louder than others. The gap between a dynamic record of the 1980s and a modern pop song can exceed 15 dB. Polaris measures how loud each song is, so that clients can even this out. Music files are never modified, and tags such as ReplayGain are not used.

## Requirements

Songs are measured with [FFmpeg](https://ffmpeg.org/), which is found in the same way as for [transcoding](TRANSCODING.md#requirements). Without FFmpeg, songs play at their original volume.

## How it works

After each scan of the collection, Polaris measures the songs it does not know yet, one at a time, in the background. This usually takes a second or two per song, and only happens once per song. Results are kept in the `loudness` folder of the cache directory. A song which is played before its turn is measured right away.

The `/api/loudness` endpoint returns the integrated loudness (EBU R 128, in LUFS) and the true peak (in dBFS) of a song.

## Web client

The web client in the Docker image aims for -20 LUFS:

- Louder songs are turned down. As most modern music is louder than that, music gets quieter overall: turn up your speakers to compensate.
- Quieter songs are turned up when there is room for it, which requires the volume slider to be below its maximum. They are never turned up to the point of distortion, so very dynamic songs can remain a little quieter than others.
- The dynamics of songs are left alone: the volume does not change within a song. The exception is a song which had not been measured when it started, whose volume is adjusted as soon as it has been.

Each user can turn this off under Settings > Preferences, with "Play all songs at a similar volume". The setting is stored in the browser.

This has no effect on iPhones and iPads, where web pages cannot change the volume of music.
