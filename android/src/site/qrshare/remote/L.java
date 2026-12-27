package site.qrshare.remote;

import java.util.Locale;

/** Tiny VI/EN string helper: Vietnamese when the phone is in Vietnamese, English otherwise. */
final class L {
    static final boolean EN = !"vi".equals(Locale.getDefault().getLanguage());

    static String t(String vi, String en) {
        return EN ? en : vi;
    }

    /** Quality presets, same numbers as the PC app (src/remote/config.rs preset_params). */
    static final int[][] PRESETS = {
            {0, 30, 0}, // automatic: decided in session.rs once the kind of connection is known
            {1280, 30, 3200},
            {1920, 60, 9500},
            {2560, 30, 10500},
            {3840, 30, 20000},
            {1920, 30, 7000},
    };
    /** Order on screen. 0 used to be plain 1080p, so nobody has to change anything to get "automatic". */
    static final int[] PRESET_ORDER = {0, 1, 5, 2, 3, 4};

    /** Width for the native side: automatic is sent as minus the widest picture this phone can decode. */
    static int width(int preset) {
        int w = PRESETS[preset][0];
        return w > 0 ? w : -VideoDecoder.maxWidth();
    }

    static String presetLabel(int i) {
        switch (i) {
            case 1: return t("720p • 30 FPS (4G, nhanh)", "720p • 30 FPS (4G, fast)");
            case 2: return t("1080p • 60 FPS (mượt)", "1080p • 60 FPS (smooth)");
            case 3: return t("2K • 30 FPS", "2K • 30 FPS");
            case 4: return t("4K gốc • 30 FPS", "4K native • 30 FPS");
            case 5: return t("1080p • 30 FPS", "1080p • 30 FPS");
            default: return t("Tự động (nét nhất mạng chịu được)", "Automatic (best the network allows)");
        }
    }

    static String presetShort(int i) {
        switch (i) {
            case 1: return "720p";
            case 2: return "1080p60";
            case 3: return "2K";
            case 4: return "4K";
            case 5: return "1080p";
            default: return t("Tự động", "Auto");
        }
    }

    static String formatId(String digits) {
        StringBuilder b = new StringBuilder();
        for (int i = 0; i < digits.length(); i++) {
            if (i == 3 || i == 6) b.append(' ');
            b.append(digits.charAt(i));
        }
        return b.toString();
    }

    static String digitsOnly(String s) {
        StringBuilder b = new StringBuilder();
        for (int i = 0; i < s.length() && b.length() < 9; i++) {
            char c = s.charAt(i);
            if (c >= '0' && c <= '9') b.append(c);
        }
        return b.toString();
    }
}
