package app.phonegallery.phone;

import java.io.File;
import java.io.IOException;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Set;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Photos and videos in the shared storage. No Android classes here, so it also runs on a PC in tests.
 * A file is named by "<storage number>:<path inside the storage>", e.g. "0:DCIM/Camera/IMG_1.jpg".
 */
final class MediaFiles {
    /** Same lists as in media.py and rust/src/media.rs. Nothing else is ever served or deleted. */
    private static final Set<String> VIDEO = new HashSet<>(Arrays.asList("mp4", "mov", "3gp", "mkv", "webm", "avi", "m4v"));
    private static final Set<String> IMAGE = new HashSet<>(Arrays.asList(
            "jpg", "jpeg", "png", "heic", "heif", "webp", "gif", "dng", "bmp", "avif"));
    private static final Set<String> SKIP = new HashSet<>(Arrays.asList("android/data", "android/obb", "lost.dir"));
    private static final List<String> PRIORITY = Arrays.asList(
            "dcim", "pictures", "movies", "download", "documents", "telegram", "whatsapp");
    /** How Android itself marks files in its trash: .trashed-<unix time of removal>-<name>. */
    private static final Pattern TRASHED = Pattern.compile("^\\.trashed-(\\d+)-(.+)$", Pattern.DOTALL);
    private static final long TRASH_SECONDS = 30L * 24 * 3600;

    interface Visitor {
        void folder(String path) throws IOException;

        void file(String id, File f) throws IOException;
    }

    private final List<File> roots;

    MediaFiles(List<File> roots) {
        this.roots = roots;
    }

    static boolean isVideo(String name) {
        return VIDEO.contains(ext(name));
    }

    static boolean isMedia(String name) {
        return VIDEO.contains(ext(name)) || IMAGE.contains(ext(name));
    }

    private static String ext(String name) {
        int i = name.lastIndexOf('.');
        return i < 0 ? "" : name.substring(i + 1).toLowerCase(Locale.ROOT);
    }

    /** The name without the trash mark, or null if the file is not in the trash. */
    static String originalName(String name) {
        Matcher m = TRASHED.matcher(name);
        return m.matches() ? m.group(2) : null;
    }

    void walk(boolean trashed, Visitor v) throws IOException {
        for (int r = 0; r < roots.size(); r++) {
            File[] tops = roots.get(r).listFiles();
            if (tops == null) continue;
            Arrays.sort(tops, new java.util.Comparator<File>() {
                @Override
                public int compare(File a, File b) {
                    int d = Integer.compare(order(a), order(b));
                    return d != 0 ? d : a.getName().compareTo(b.getName());
                }
            });
            for (File f : tops) visit(r, f, "", trashed, v);
        }
    }

    private static int order(File f) {
        int i = PRIORITY.indexOf(f.getName().toLowerCase(Locale.ROOT));
        return i < 0 ? 99 : i;
    }

    private void visit(int root, File f, String parent, boolean trashed, Visitor v) throws IOException {
        String name = f.getName();
        String path = parent.isEmpty() ? name : parent + "/" + name;
        if (f.isDirectory()) {
            if (name.startsWith(".") || SKIP.contains(path.toLowerCase(Locale.ROOT))) return;
            v.folder(path);
            File[] kids = f.listFiles();
            if (kids == null) return;
            for (File k : kids) visit(root, k, path, trashed, v);
            return;
        }
        if (allowedName(name, trashed) && f.length() > 0) v.file(root + ":" + path, f);
    }

    /** A plain photo or video, or (only when asked) one that lies in the trash. */
    private static boolean allowedName(String name, boolean trashed) {
        String orig = originalName(name);
        if (orig != null) return trashed && isMedia(orig);
        return !name.startsWith(".") && isMedia(name);
    }

    /** The file behind an id, or null if there is no such photo or video. Never leaves the shared storage. */
    File find(String id) {
        int c = id == null ? -1 : id.indexOf(':');
        if (c < 1) return null;
        int root;
        try {
            root = Integer.parseInt(id.substring(0, c));
        } catch (NumberFormatException e) {
            return null;
        }
        if (root < 0 || root >= roots.size()) return null;
        String[] parts = id.substring(c + 1).split("/", -1);
        StringBuilder dir = new StringBuilder();
        for (int i = 0; i < parts.length; i++) {
            String p = parts[i];
            if (p.isEmpty() || p.indexOf('\0') >= 0) return null;
            if (i == parts.length - 1) {
                if (!allowedName(p, true)) return null;
            } else {
                if (p.startsWith(".")) return null; // also "..": no way out of the storage
                dir.append(i > 0 ? "/" : "").append(p);
                if (SKIP.contains(dir.toString().toLowerCase(Locale.ROOT))) return null;
            }
        }
        File f = new File(roots.get(root), id.substring(c + 1));
        return f.isFile() ? f : null;
    }

    /** Deletes, moves to the Android trash or takes back from it. Returns the new id, or null when the file is gone for good. */
    String change(String id, String mode, String size) throws IOException {
        File f = find(id);
        if (f == null) throw new IOException("файла уже нет на телефоне, обновите список");
        // only the file the user saw: another one may have taken its name since then
        if (!String.valueOf(f.length()).equals(size)) throw new IOException("файл изменился после сканирования, обновите список");
        String orig = originalName(f.getName());
        if ("forever".equals(mode)) {
            if (!f.delete()) throw new IOException("Android не дал удалить файл");
            return null;
        }
        String name;
        if ("trash".equals(mode)) {
            if (orig != null) return id;
            name = ".trashed-" + (System.currentTimeMillis() / 1000 + TRASH_SECONDS) + "-" + f.getName();
        } else if ("restore".equals(mode)) {
            if (orig == null) return id;
            name = freeName(f.getParentFile(), orig);
        } else {
            throw new IOException("неизвестное действие");
        }
        File to = new File(f.getParentFile(), name);
        if (to.exists() || !f.renameTo(to)) throw new IOException("Android не дал переместить файл");
        return id.substring(0, id.length() - f.getName().length()) + name;
    }

    /** renameTo silently replaces an existing file, so a restored photo must not take the name of another one. */
    private static String freeName(File dir, String name) {
        int dot = name.lastIndexOf('.');
        String res = name;
        for (int n = 1; new File(dir, res).exists(); n++) {
            res = name.substring(0, dot) + " (" + n + ")" + name.substring(dot);
        }
        return res;
    }
}
