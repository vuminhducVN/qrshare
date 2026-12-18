package site.qrshare.remote;

import android.view.KeyEvent;

/** Android KeyEvent keycodes -> Windows virtual-key codes. */
final class KeyMap {
    static final int VK_BACK = 0x08, VK_TAB = 0x09, VK_RETURN = 0x0D, VK_ESCAPE = 0x1B, VK_SPACE = 0x20;
    static final int VK_PRIOR = 0x21, VK_NEXT = 0x22, VK_END = 0x23, VK_HOME = 0x24;
    static final int VK_LEFT = 0x25, VK_UP = 0x26, VK_RIGHT = 0x27, VK_DOWN = 0x28;
    static final int VK_SNAPSHOT = 0x2C, VK_INSERT = 0x2D, VK_DELETE = 0x2E;
    static final int VK_LWIN = 0x5B, VK_APPS = 0x5D;
    static final int VK_LSHIFT = 0xA0, VK_LCONTROL = 0xA2, VK_LMENU = 0xA4;
    static final int VK_F1 = 0x70;

    private KeyMap() {}

    static int vk(int kc) {
        if (kc >= KeyEvent.KEYCODE_A && kc <= KeyEvent.KEYCODE_Z) return 0x41 + (kc - KeyEvent.KEYCODE_A);
        if (kc >= KeyEvent.KEYCODE_0 && kc <= KeyEvent.KEYCODE_9) return 0x30 + (kc - KeyEvent.KEYCODE_0);
        if (kc >= KeyEvent.KEYCODE_F1 && kc <= KeyEvent.KEYCODE_F12) return VK_F1 + (kc - KeyEvent.KEYCODE_F1);
        if (kc >= KeyEvent.KEYCODE_NUMPAD_0 && kc <= KeyEvent.KEYCODE_NUMPAD_9) return 0x60 + (kc - KeyEvent.KEYCODE_NUMPAD_0);
        switch (kc) {
            case KeyEvent.KEYCODE_ENTER: case KeyEvent.KEYCODE_NUMPAD_ENTER: return VK_RETURN;
            case KeyEvent.KEYCODE_DEL: return VK_BACK;
            case KeyEvent.KEYCODE_FORWARD_DEL: return VK_DELETE;
            case KeyEvent.KEYCODE_TAB: return VK_TAB;
            case KeyEvent.KEYCODE_SPACE: return VK_SPACE;
            case KeyEvent.KEYCODE_ESCAPE: return VK_ESCAPE;
            case KeyEvent.KEYCODE_DPAD_UP: return VK_UP;
            case KeyEvent.KEYCODE_DPAD_DOWN: return VK_DOWN;
            case KeyEvent.KEYCODE_DPAD_LEFT: return VK_LEFT;
            case KeyEvent.KEYCODE_DPAD_RIGHT: return VK_RIGHT;
            case KeyEvent.KEYCODE_MOVE_HOME: return VK_HOME;
            case KeyEvent.KEYCODE_MOVE_END: return VK_END;
            case KeyEvent.KEYCODE_PAGE_UP: return VK_PRIOR;
            case KeyEvent.KEYCODE_PAGE_DOWN: return VK_NEXT;
            case KeyEvent.KEYCODE_INSERT: return VK_INSERT;
            case KeyEvent.KEYCODE_SHIFT_LEFT: return VK_LSHIFT;
            case KeyEvent.KEYCODE_SHIFT_RIGHT: return 0xA1;
            case KeyEvent.KEYCODE_CTRL_LEFT: return VK_LCONTROL;
            case KeyEvent.KEYCODE_CTRL_RIGHT: return 0xA3;
            case KeyEvent.KEYCODE_ALT_LEFT: return VK_LMENU;
            case KeyEvent.KEYCODE_ALT_RIGHT: return 0xA5;
            case KeyEvent.KEYCODE_META_LEFT: return VK_LWIN;
            case KeyEvent.KEYCODE_META_RIGHT: return 0x5C;
            case KeyEvent.KEYCODE_CAPS_LOCK: return 0x14;
            case KeyEvent.KEYCODE_NUM_LOCK: return 0x90;
            case KeyEvent.KEYCODE_SCROLL_LOCK: return 0x91;
            case KeyEvent.KEYCODE_SYSRQ: return VK_SNAPSHOT;
            case KeyEvent.KEYCODE_BREAK: return 0x13;
            case KeyEvent.KEYCODE_MENU: return VK_APPS;
            case KeyEvent.KEYCODE_GRAVE: return 0xC0;
            case KeyEvent.KEYCODE_MINUS: return 0xBD;
            case KeyEvent.KEYCODE_EQUALS: return 0xBB;
            case KeyEvent.KEYCODE_LEFT_BRACKET: return 0xDB;
            case KeyEvent.KEYCODE_RIGHT_BRACKET: return 0xDD;
            case KeyEvent.KEYCODE_BACKSLASH: return 0xDC;
            case KeyEvent.KEYCODE_SEMICOLON: return 0xBA;
            case KeyEvent.KEYCODE_APOSTROPHE: return 0xDE;
            case KeyEvent.KEYCODE_COMMA: return 0xBC;
            case KeyEvent.KEYCODE_PERIOD: return 0xBE;
            case KeyEvent.KEYCODE_SLASH: return 0xBF;
            case KeyEvent.KEYCODE_NUMPAD_DIVIDE: return 0x6F;
            case KeyEvent.KEYCODE_NUMPAD_MULTIPLY: return 0x6A;
            case KeyEvent.KEYCODE_NUMPAD_SUBTRACT: return 0x6D;
            case KeyEvent.KEYCODE_NUMPAD_ADD: return 0x6B;
            case KeyEvent.KEYCODE_NUMPAD_DOT: return 0x6E;
            case KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE: return 0xB3;
            case KeyEvent.KEYCODE_MEDIA_NEXT: return 0xB0;
            case KeyEvent.KEYCODE_MEDIA_PREVIOUS: return 0xB1;
            default: return 0;
        }
    }

    static boolean extended(int vk) {
        switch (vk) {
            case VK_PRIOR: case VK_NEXT: case VK_END: case VK_HOME:
            case VK_LEFT: case VK_UP: case VK_RIGHT: case VK_DOWN:
            case VK_INSERT: case VK_DELETE: case VK_LWIN: case 0x5C: case VK_APPS:
            case 0xA3: case 0xA5: case 0x6F: case VK_SNAPSHOT:
                return true;
            default:
                return false;
        }
    }

    /** VK for a single typed char when a modifier is armed (Ctrl+C, Alt+F...). 0 = none. */
    static int vkForChar(char c) {
        if (c >= 'a' && c <= 'z') return 0x41 + (c - 'a');
        if (c >= 'A' && c <= 'Z') return 0x41 + (c - 'A');
        if (c >= '0' && c <= '9') return 0x30 + (c - '0');
        switch (c) {
            case ' ': return VK_SPACE;
            case '\n': return VK_RETURN;
            case '\t': return VK_TAB;
            case '-': return 0xBD;
            case '=': case '+': return 0xBB;
            case ',': return 0xBC;
            case '.': return 0xBE;
            case '/': return 0xBF;
            case ';': return 0xBA;
            case '\'': return 0xDE;
            case '[': return 0xDB;
            case ']': return 0xDD;
            case '\\': return 0xDC;
            case '`': return 0xC0;
            default: return 0;
        }
    }
}
