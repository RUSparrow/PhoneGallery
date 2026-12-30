package app.phonegallery.phone;

import java.io.File;
import java.nio.file.Files;
import java.util.Collections;

/** The phone's server on a PC: java -cp … app.phonegallery.phone.DesktopPhone <folder> <port>. Prints the pairing code. */
final class DesktopPhone implements Server.Host {
    private final File root;
    private final java.util.Set<String> keys = Collections.synchronizedSet(new java.util.HashSet<String>());
    private Server server;
    private Identity me;

    private DesktopPhone(File root) {
        this.root = root;
    }

    public static void main(String[] a) throws Exception {
        DesktopPhone p = new DesktopPhone(new File(a[0]));
        // through the saved form, as on a real phone; a third argument is a file to keep it in
        File id = a.length > 2 ? new File(a[2]) : null;
        String saved = id != null && id.exists() ? new String(Files.readAllBytes(id.toPath()), "UTF-8") : Identity.create().save();
        if (id != null) Files.write(id.toPath(), saved.getBytes("UTF-8"));
        p.me = Identity.load(saved);
        p.server = new Server(p);
        p.server.start(Integer.parseInt(a[1]));
        p.changed();
    }

    public String id() { return "test-phone"; }

    public String name() { return "Тестовый \"телефон\" 📱"; }

    public String version() { return "test"; }

    public Identity identity() { return me; }

    public MediaFiles files() { return new MediaFiles(Collections.singletonList(root)); }

    /** A picture lying next to the media, so that a test can tell that the right thumbnail came back. */
    public byte[] thumb(File f) {
        try {
            File t = new File(root, ".thumb/" + f.getName());
            return t.exists() ? Files.readAllBytes(t.toPath()) : null;
        } catch (java.io.IOException e) {
            return null;
        }
    }

    public boolean knownKey(String key) { return keys.contains(key); }

    public void addPc(String pc, String key) { keys.add(key); }

    public void changed() {
        System.out.println("CODE " + server.code());
        System.out.flush();
    }
}
