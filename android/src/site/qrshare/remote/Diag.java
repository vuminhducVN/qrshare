package site.qrshare.remote;

import android.content.Context;

import java.io.File;
import java.io.FileOutputStream;
import java.text.SimpleDateFormat;
import java.util.Date;
import java.util.Locale;

/**
 * Small log on the phone itself (Android/data/site.qrshare.remote/files/log.txt), for problems that only
 * show up away from home. Counts and connection states only: never IDs, passwords or what is typed.
 */
final class Diag {
    private static final long MAX = 512 * 1024;
    private static File file;
    private static final SimpleDateFormat TIME = new SimpleDateFormat("MM-dd HH:mm:ss.SSS ", Locale.US);

    /** What happened since the last summary line. UI thread only. */
    static int touches, cancels, moves, clicks, wheels, keys;
    private static int quiet;

    private Diag() {}

    static void open(Context c) {
        try {
            File dir = c.getExternalFilesDir(null);
            if (dir == null) return;
            file = new File(dir, "log.txt");
            if (file.length() > MAX) file.renameTo(new File(dir, "log_old.txt"));
        } catch (Exception e) {
            file = null;
        }
    }

    static synchronized void log(String s) {
        if (file == null) return;
        try (FileOutputStream o = new FileOutputStream(file, true)) {
            o.write((TIME.format(new Date()) + s + "\n").getBytes("UTF-8"));
        } catch (Exception ignored) {
        }
    }

    /** Called every second; writes a line when there was input or trouble, otherwise once a minute. */
    static void tick(String state, int kbps, int unconfirmed) {
        boolean busy = touches + cancels + moves + clicks + wheels + keys > 0 || kbps == 0 || unconfirmed > 0;
        if (!busy && ++quiet < 60) return;
        quiet = 0;
        log(state + " waiting=" + unconfirmed + " touch=" + touches + " cancel=" + cancels + " move=" + moves
                + " click=" + clicks + " wheel=" + wheels + " key=" + keys);
        touches = cancels = moves = clicks = wheels = keys = 0;
    }
}
