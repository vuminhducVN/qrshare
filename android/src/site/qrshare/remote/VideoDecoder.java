package site.qrshare.remote;

import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaCodecList;
import android.media.MediaFormat;
import android.os.Build;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Process;
import android.os.SystemClock;
import android.view.Surface;

import java.nio.ByteBuffer;
import java.util.ArrayDeque;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * Hardware H.264 decoding (MediaCodec, async mode) straight onto the TextureView's Surface.
 * Frames are Annex-B access units; keyframes carry SPS/PPS inline (see src/remote/h264.rs).
 */
final class VideoDecoder {
    interface Host {
        void requestKeyframe();
        /** Called on the decoder thread right before the codec is configured for a new size. */
        void onVideoSize(int w, int h);
        /** This phone cannot keep up with pictures above 1080p, whatever its codec list claims. */
        void onTooLarge();
    }

    private static final class Frame {
        final byte[] data;
        final int w, h;
        final boolean key;

        Frame(byte[] d, int w, int h, boolean k) {
            data = d;
            this.w = w;
            this.h = h;
            key = k;
        }
    }

    private static int maxWidth;

    static synchronized void limitTo1080() {
        maxWidth = 1920;
    }

    /** Widest 16:9 picture the hardware decoder handles at 30 fps: 3840, 2560 or 1920. */
    static synchronized int maxWidth() {
        if (maxWidth > 0) return maxWidth;
        maxWidth = 1920;
        try {
            for (MediaCodecInfo i : new MediaCodecList(MediaCodecList.REGULAR_CODECS).getCodecInfos()) {
                if (i.isEncoder() || (Build.VERSION.SDK_INT >= 29 && !i.isHardwareAccelerated())) continue;
                for (String type : i.getSupportedTypes()) {
                    if (!type.equalsIgnoreCase(MediaFormat.MIMETYPE_VIDEO_AVC)) continue;
                    MediaCodecInfo.VideoCapabilities v = i.getCapabilitiesForType(type).getVideoCapabilities();
                    for (int[] s : new int[][] {{3840, 2160}, {2560, 1440}}) {
                        if (s[0] > maxWidth && v.areSizeAndRateSupported(s[0], s[1], 30)) maxWidth = s[0];
                    }
                }
            }
        } catch (Exception ignored) {
            // odd vendor codec list: 1080p always works
        }
        return maxWidth;
    }

    /** Frames rendered to the screen (diagnostics / self-test). */
    static volatile long rendered;

    private final Host host;
    private final HandlerThread thread;
    private final Handler handler;
    private final AtomicInteger queued = new AtomicInteger();
    private final ArrayDeque<Integer> inputs = new ArrayDeque<>();
    private final ArrayDeque<Frame> pending = new ArrayDeque<>();

    private MediaCodec codec;
    private Surface surface;
    private int cw, ch;
    private boolean needKey = true;
    private int failures;
    private long feedingSince;
    private boolean toldTooLarge;
    private long lastKeyReq;
    private long pts;
    private volatile boolean quit;

    VideoDecoder(Host host) {
        this.host = host;
        thread = new HandlerThread("qrs-decoder", Process.THREAD_PRIORITY_DISPLAY);
        thread.start();
        handler = new Handler(thread.getLooper());
    }

    void setSurface(final Surface s) {
        handler.post(() -> {
            releaseCodec();
            surface = s;
            needKey = true;
            askKey(true);
        });
    }

    /** Any thread (native worker). */
    void submit(byte[] data, int w, int h, boolean key) {
        if (quit) return;
        if (queued.get() > 6 && !key) {
            // Decoder is behind: drop and resync on the next keyframe.
            handler.post(() -> {
                needKey = true;
                askKey(false);
            });
            return;
        }
        queued.incrementAndGet();
        final Frame f = new Frame(data, w, h, key);
        handler.post(() -> {
            queued.decrementAndGet();
            onFrame(f);
        });
    }

    void quit() {
        quit = true;
        handler.post(() -> {
            releaseCodec();
            thread.quitSafely();
        });
    }

    private void onFrame(Frame f) {
        if (surface == null || quit) return;
        if (needKey && !f.key) {
            askKey(false);
            return;
        }
        if (codec == null || f.w != cw || f.h != ch) {
            if (!f.key) {
                needKey = true;
                askKey(false);
                return;
            }
            if (!create(f)) {
                needKey = true;
                askKey(false);
                return;
            }
        }
        needKey = false;
        // Pictures go in but none comes out: the screen stands still, pointer included.
        long now = SystemClock.uptimeMillis();
        if (feedingSince == 0) feedingSince = now;
        if (now - feedingSince > 2500) tooLarge();
        pending.add(f);
        if (pending.size() > 4) {
            pending.clear();
            if (++failures >= 6) tooLarge();
            needKey = true;
            askKey(false);
            return;
        }
        feed();
    }

    private void feed() {
        while (codec != null && !inputs.isEmpty() && !pending.isEmpty()) {
            int idx = inputs.poll();
            Frame f = pending.poll();
            try {
                ByteBuffer b = codec.getInputBuffer(idx);
                if (b == null || f.data.length > b.capacity()) {
                    codec.queueInputBuffer(idx, 0, 0, 0, 0);
                    needKey = true;
                    askKey(false);
                    continue;
                }
                b.clear();
                b.put(f.data);
                pts += 16_666;
                codec.queueInputBuffer(idx, 0, f.data.length, pts, f.key ? MediaCodec.BUFFER_FLAG_KEY_FRAME : 0);
            } catch (Exception e) {
                reset();
                return;
            }
        }
    }

    private boolean create(Frame f) {
        releaseCodec();
        try {
            host.onVideoSize(f.w, f.h);
            MediaFormat fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, f.w, f.h);
            byte[][] csd = spsPps(f.data);
            if (csd[0] != null && csd[1] != null) {
                fmt.setByteBuffer("csd-0", ByteBuffer.wrap(csd[0]));
                fmt.setByteBuffer("csd-1", ByteBuffer.wrap(csd[1]));
            }
            fmt.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, Math.max(f.w * f.h, 1 << 20));
            fmt.setInteger(MediaFormat.KEY_PRIORITY, 0);
            if (Build.VERSION.SDK_INT >= 30) fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1);
            // Vendor low-latency switches (ignored where unknown).
            fmt.setInteger("vendor.qti-ext-dec-low-latency.enable", 1);
            fmt.setInteger("vendor.rtc-ext-dec-low-latency.enable", 1);

            final MediaCodec c = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC);
            c.setCallback(new MediaCodec.Callback() {
                @Override
                public void onInputBufferAvailable(MediaCodec mc, int index) {
                    if (mc != codec) return;
                    inputs.add(index);
                    feed();
                }

                @Override
                public void onOutputBufferAvailable(MediaCodec mc, int index, MediaCodec.BufferInfo info) {
                    if (mc != codec) return;
                    try {
                        mc.releaseOutputBuffer(index, true);
                        rendered++;
                        feedingSince = 0;
                        if (rendered % 300 == 0) failures = 0;
                    } catch (Exception ignored) {
                    }
                }

                @Override
                public void onError(MediaCodec mc, MediaCodec.CodecException e) {
                    if (mc == codec) reset();
                }

                @Override
                public void onOutputFormatChanged(MediaCodec mc, MediaFormat format) {
                }
            }, handler);
            codec = c;
            try {
                c.configure(fmt, surface, null, 0);
            } catch (Exception vendorKeyRejected) {
                fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, f.w, f.h);
                if (csd[0] != null && csd[1] != null) {
                    fmt.setByteBuffer("csd-0", ByteBuffer.wrap(csd[0]));
                    fmt.setByteBuffer("csd-1", ByteBuffer.wrap(csd[1]));
                }
                fmt.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, Math.max(f.w * f.h, 1 << 20));
                c.configure(fmt, surface, null, 0);
            }
            c.start();
            cw = f.w;
            ch = f.h;
            feedingSince = 0;
            return true;
        } catch (Exception e) {
            cw = f.w;
            ch = f.h;
            tooLarge();
            releaseCodec();
            return false;
        }
    }

    private void tooLarge() {
        if (cw <= 1920 && ch <= 1920 || toldTooLarge) return;
        toldTooLarge = true;
        host.onTooLarge();
    }

    private void reset() {
        if (++failures >= 2) tooLarge();
        releaseCodec();
        needKey = true;
        askKey(true);
    }

    private void releaseCodec() {
        MediaCodec c = codec;
        codec = null;
        inputs.clear();
        pending.clear();
        cw = ch = 0;
        if (c != null) {
            try {
                c.stop();
            } catch (Exception ignored) {
            }
            try {
                c.release();
            } catch (Exception ignored) {
            }
        }
    }

    private void askKey(boolean force) {
        long now = SystemClock.uptimeMillis();
        if (force || now - lastKeyReq > 300) {
            lastKeyReq = now;
            host.requestKeyframe();
        }
    }

    /** Extracts SPS (NAL 7) and PPS (NAL 8), each with a 4-byte start code. */
    static byte[][] spsPps(byte[] d) {
        byte[][] out = new byte[2][];
        int n = d.length;
        int i = 0;
        int start = -1;
        while (i + 3 <= n) {
            int sc = 0;
            if (i + 3 < n && d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 0 && d[i + 3] == 1) sc = 4;
            else if (d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1) sc = 3;
            if (sc > 0) {
                if (start >= 0) take(d, start, i, out);
                start = i + sc;
                i += sc;
                if (out[0] != null && out[1] != null) return out;
            } else {
                i++;
            }
        }
        if (start >= 0) take(d, start, n, out);
        return out;
    }

    private static void take(byte[] d, int s, int e, byte[][] out) {
        if (s >= e) return;
        int type = d[s] & 0x1f;
        int slot = type == 7 ? 0 : type == 8 ? 1 : -1;
        if (slot < 0 || out[slot] != null) return;
        while (e > s && d[e - 1] == 0) e--; // trailing zero bytes belong to the next start code
        byte[] b = new byte[4 + (e - s)];
        b[3] = 1;
        System.arraycopy(d, s, b, 4, e - s);
        out[slot] = b;
    }
}
