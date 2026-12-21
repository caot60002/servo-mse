# Experimental Media Source Extensions backend

The `mse-audio` branch adds window-scoped `MediaSource` object URLs and connects `SourceBuffer` operations to the GStreamer MSE library. The initial target is unencrypted AAC in fragmented MP4. The implementation is gated behind both a build feature and a runtime preference.

## Build and run

Use GStreamer 1.24 or newer with development files, the MSE plugin, an MP4 demuxer and an AAC decoder. The Windows dependencies installed by Servo 0.9.0 use GStreamer 1.22 and need to be replaced in the build environment for this feature.

```sh
cargo build -p servoshell --features media-gstreamer-mse
cargo test -p servo-media-gstreamer --features media-source appends_and_reports_buffered_aac_fragments
```

Run the resulting Servoshell with `--pref=dom_media_source_enabled`. The test uses the AAC fixture from Servo's Web Platform Tests. It appends initialization and media bytes in separate updates, checks the buffered time range and reads decoded PCM from a GStreamer sink.

On Windows, copy the build's `libEGL.dll` and `libGLESv2.dll` next to `servoshell.exe` when building directly with Cargo. Make the matching GStreamer runtime DLLs and plugin directory available to the executable.

## Verification

- The Windows build completed with GStreamer 1.28.10. The backend test opened `mse://` through `playbin3`, appended the AAC fixture, and read PCM samples.
- A WebDriver test on a local page exercised the JavaScript constructor, `URL.createObjectURL()`, typed-array appends, revocation after attachment, `endOfStream()`, and `HTMLMediaElement.play()`. The audio reached `HAVE_ENOUGH_DATA` and its playback clock advanced.
- The [official SoundCloud widget](https://developers.soundcloud.com/docs/api/html5-widget) for [Crab Rave](https://soundcloud.com/monstercat/noisestorm-crab-rave) reported continuous progress for 17.7 seconds in one run. Servoshell recorded widget JavaScript errors in the console even though progress continued during the sample. The result covers the widget in a signed-out session.
- Seeking in the widget still needs verification. A request for 20 seconds returned a progress sample at 16.8 seconds after eight seconds. A separate test on the full SoundCloud track page timed out while querying the DOM.

This prototype covers the window and object URL path. Worker-side Media Source and cross-window object URL resolution are outside its current coverage. The Web Platform Tests remain the source of truth for conformance.
