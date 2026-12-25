package app.phonegallery.phone;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.RandomAccessFile;
import java.net.DatagramPacket;
import java.net.DatagramSocket;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.security.SecureRandom;
import java.util.HashMap;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.Semaphore;
import java.util.concurrent.SynchronousQueue;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;

/**
 * What the PC talks to: a small HTTP server plus an answer to "is there a phone here?" broadcasts.
 * No Android classes here, so it also runs on a PC in tests (android/test/DesktopPhone.java).
 *
 * <pre>
 * GET  /hello                      who is it (no access needed)
 * POST /pair?code=123456&pc=name   the code from the phone's screen in exchange for a permanent key
 * GET  /check                      200 if the key is good
 * GET  /list[?trashed=1]           one JSON object per line: {"dir"} while walking, {"id","s","m"} per file, {"end"}
 * GET  /thumb?id=                  JPEG, or 204
 * GET  /file?id=                   the file, supports Range
 * POST /change?id=&size=&mode=     trash | restore | forever; answers with the new id, null when deleted for good
 * </pre>
 * Everything but /hello and /pair needs "Authorization: Bearer <key>".
 */
final class Server {
    static final int PORT = 8767;
    static final String ASK = "PHONEGALLERY?";
    private static final int MAX_TRIES = 5;
    private static final long BLOCK_MS = 30_000;

    /** What differs between a real phone and a test. */
    interface Host {
        String id();

        String name();

        String version();

        MediaFiles files();

        /** JPEG, or null if there is no picture. */
        byte[] thumb(File f);

        boolean knownKey(String key);

        void addPc(String pc, String key);

        /** The pairing code changed or a PC was added. */
        void changed();
    }

    private final Host host;
    private final SecureRandom random = new SecureRandom();
    private final ThreadPoolExecutor pool = new ThreadPoolExecutor(2, 32, 30, TimeUnit.SECONDS, new SynchronousQueue<Runnable>());
    /** Decoding pictures takes a lot of memory. */
    private final Semaphore thumbs = new Semaphore(3);
    private ServerSocket tcp;
    private DatagramSocket udp;
    private volatile boolean stopped;
    private volatile long lastUse = System.currentTimeMillis();
    private String code;
    private int tries;
    private long blockedUntil;

    Server(Host host) {
        this.host = host;
        newCode();
    }

    void start(int port) throws IOException {
        tcp = new ServerSocket();
        tcp.setReuseAddress(true);
        tcp.bind(new InetSocketAddress(port));
        try {
            udp = new DatagramSocket(null);
            udp.setReuseAddress(true);
            udp.bind(new InetSocketAddress(port));
        } catch (IOException e) {
            stop();
            throw e;
        }
        new Thread("accept") {
            @Override
            public void run() {
                accept();
            }
        }.start();
        new Thread("discovery") {
            @Override
            public void run() {
                answer();
            }
        }.start();
    }

    void stop() {
        stopped = true;
        try {
            if (tcp != null) tcp.close();
        } catch (IOException ignored) {
        }
        if (udp != null) udp.close();
        pool.shutdownNow();
    }

    synchronized String code() {
        return code;
    }

    /** When a paired PC last asked for something. */
    long lastUse() {
        return lastUse;
    }

    private synchronized void newCode() {
        code = String.format(Locale.ROOT, "%06d", random.nextInt(1_000_000));
        tries = 0;
    }

    private void accept() {
        while (!stopped) {
            final Socket s;
            try {
                s = tcp.accept();
            } catch (IOException e) {
                if (stopped) return;
                pause();
                continue;
            }
            try {
                pool.execute(new Runnable() {
                    @Override
                    public void run() {
                        serve(s);
                    }
                });
            } catch (RejectedExecutionException e) {
                close(s);
            }
        }
    }

    private void answer() {
        byte[] buf = new byte[64];
        while (!stopped) {
            try {
                DatagramPacket p = new DatagramPacket(buf, buf.length);
                udp.receive(p);
                String q = new String(p.getData(), 0, p.getLength(), StandardCharsets.UTF_8);
                if (!q.equals(ASK)) continue;
                byte[] a = hello().getBytes(StandardCharsets.UTF_8);
                udp.send(new DatagramPacket(a, a.length, p.getSocketAddress()));
            } catch (IOException e) {
                if (stopped) return;
                pause();
            }
        }
    }

    private static void pause() {
        try {
            Thread.sleep(200);
        } catch (InterruptedException ignored) {
        }
    }

    private static void close(Socket s) {
        try {
            s.close();
        } catch (IOException ignored) {
        }
    }

    private String hello() {
        return "{\"app\":\"PhoneGallery\",\"id\":" + json(host.id()) + ",\"name\":" + json(host.name())
                + ",\"version\":" + json(host.version()) + ",\"port\":" + tcp.getLocalPort() + "}";
    }

    // ------------------------------------------------------------ HTTP
    private void serve(Socket s) {
        try {
            s.setSoTimeout(15_000);
            s.setTcpNoDelay(true);
            InputStream in = new BufferedInputStream(s.getInputStream());
            OutputStream out = new BufferedOutputStream(s.getOutputStream(), 1 << 16);
            String line = readLine(in);
            if (line == null) return;
            String[] req = line.split(" ");
            Map<String, String> headers = new HashMap<>();
            for (int n = 0; n < 100; n++) {
                String h = readLine(in);
                if (h == null || h.isEmpty()) break;
                int c = h.indexOf(':');
                if (c > 0) headers.put(h.substring(0, c).trim().toLowerCase(Locale.ROOT), h.substring(c + 1).trim());
            }
            if (req.length < 2) {
                error(out, 400, "плохой запрос");
            } else {
                handle(req[0], req[1], headers, out);
            }
            out.flush();
        } catch (IOException ignored) { // the PC went away
        } catch (RuntimeException e) {
            e.printStackTrace();
        } finally {
            close(s);
        }
    }

    private static String readLine(InputStream in) throws IOException {
        ByteArrayOutputStream b = new ByteArrayOutputStream();
        int c;
        while ((c = in.read()) >= 0 && c != '\n') {
            if (c != '\r') b.write(c);
            if (b.size() > 16_384) throw new IOException("line too long");
        }
        return c < 0 && b.size() == 0 ? null : b.toString("UTF-8");
    }

    private void handle(String method, String url, Map<String, String> headers, OutputStream out) throws IOException {
        int qm = url.indexOf('?');
        String path = qm < 0 ? url : url.substring(0, qm);
        Map<String, String> q = new HashMap<>();
        try {
            for (String kv : qm < 0 ? new String[0] : url.substring(qm + 1).split("&")) {
                int e = kv.indexOf('=');
                if (e > 0) q.put(URLDecoder.decode(kv.substring(0, e), "UTF-8"), URLDecoder.decode(kv.substring(e + 1), "UTF-8"));
            }
        } catch (IllegalArgumentException e) {
            error(out, 400, "плохой запрос");
            return;
        }
        boolean get = method.equals("GET"), post = method.equals("POST");
        if (get && path.equals("/hello")) {
            json(out, 200, hello());
            return;
        }
        if (post && path.equals("/pair")) {
            pair(q, out);
            return;
        }
        String auth = headers.get("authorization");
        if (auth == null || !auth.startsWith("Bearer ") || !host.knownKey(auth.substring(7))) {
            error(out, 401, "этот компьютер не подключён к телефону");
            return;
        }
        lastUse = System.currentTimeMillis();
        if (get && path.equals("/check")) {
            json(out, 200, "{\"ok\":true}");
        } else if (get && path.equals("/list")) {
            list("1".equals(q.get("trashed")), out);
        } else if (get && path.equals("/thumb")) {
            thumb(host.files().find(q.get("id")), out);
        } else if (get && path.equals("/file")) {
            file(host.files().find(q.get("id")), headers.get("range"), out);
        } else if (post && path.equals("/change")) {
            try {
                String id = host.files().change(q.get("id"), q.get("mode"), q.get("size"));
                json(out, 200, "{\"ok\":true,\"id\":" + (id == null ? "null" : json(id)) + "}");
            } catch (IOException e) {
                error(out, 409, e.getMessage());
            }
        } else {
            error(out, 404, "нет такого адреса");
        }
    }

    private void pair(Map<String, String> q, OutputStream out) throws IOException {
        String key = null;
        synchronized (this) {
            if (System.currentTimeMillis() < blockedUntil) {
                error(out, 429, "Слишком много неверных кодов. Подождите полминуты и введите новый код с телефона.");
                return;
            }
            if (same(code, q.get("code"))) {
                byte[] b = new byte[32];
                random.nextBytes(b);
                StringBuilder sb = new StringBuilder();
                for (byte x : b) sb.append(String.format(Locale.ROOT, "%02x", x));
                key = sb.toString();
                String pc = q.get("pc");
                pc = pc == null || pc.trim().isEmpty() ? "Компьютер" : pc.trim();
                host.addPc(pc.length() > 60 ? pc.substring(0, 60) : pc, key);
                newCode(); // one code, one PC
            } else if (++tries >= MAX_TRIES) {
                blockedUntil = System.currentTimeMillis() + BLOCK_MS;
                newCode();
            }
        }
        host.changed();
        if (key == null) error(out, 403, "Неверный код. Посмотрите его на экране телефона.");
        else json(out, 200, "{\"id\":" + json(host.id()) + ",\"name\":" + json(host.name()) + ",\"key\":" + json(key) + "}");
    }

    static boolean same(String a, String b) {
        return b != null && MessageDigest.isEqual(a.getBytes(StandardCharsets.UTF_8), b.getBytes(StandardCharsets.UTF_8));
    }

    private void list(boolean trashed, final OutputStream out) throws IOException {
        head(out, 200, "application/x-ndjson; charset=utf-8", -1, null);
        host.files().walk(trashed, new MediaFiles.Visitor() {
            @Override
            public void folder(String path) throws IOException {
                line("{\"dir\":" + json(path) + "}");
            }

            @Override
            public void file(String id, File f) throws IOException {
                line("{\"id\":" + json(id) + ",\"s\":" + f.length() + ",\"m\":" + f.lastModified() + "}");
            }

            private void line(String s) throws IOException {
                out.write((s + "\n").getBytes(StandardCharsets.UTF_8));
            }
        });
        out.write("{\"end\":true}\n".getBytes(StandardCharsets.UTF_8)); // without it the PC knows the list was cut off
    }

    private void thumb(File f, OutputStream out) throws IOException {
        if (f == null) {
            error(out, 404, "файла уже нет на телефоне");
            return;
        }
        byte[] b;
        thumbs.acquireUninterruptibly();
        try {
            b = host.thumb(f);
        } finally {
            thumbs.release();
        }
        if (b == null) {
            head(out, 204, null, 0, null);
            return;
        }
        head(out, 200, "image/jpeg", b.length, null);
        out.write(b);
    }

    private void file(File f, String range, OutputStream out) throws IOException {
        if (f == null) {
            error(out, 404, "файла уже нет на телефоне");
            return;
        }
        try (RandomAccessFile r = new RandomAccessFile(f, "r")) {
            long size = r.length(), start = 0, end = size - 1;
            boolean part = range != null && range.startsWith("bytes=");
            if (part) {
                String[] ab = range.substring(6).split(",")[0].trim().split("-", 2);
                try {
                    if (ab[0].isEmpty()) {
                        start = Math.max(0, size - Long.parseLong(ab[1]));
                    } else {
                        start = Long.parseLong(ab[0]);
                        if (ab.length > 1 && !ab[1].isEmpty()) end = Math.min(end, Long.parseLong(ab[1]));
                    }
                } catch (RuntimeException e) {
                    part = false;
                    start = 0;
                    end = size - 1;
                }
                if (part && start > end) {
                    head(out, 416, null, 0, "bytes */" + size);
                    return;
                }
            }
            head(out, part ? 206 : 200, "application/octet-stream", end - start + 1,
                    part ? "bytes " + start + "-" + end + "/" + size : null);
            r.seek(start);
            byte[] buf = new byte[1 << 18];
            long left = end - start + 1;
            while (left > 0) {
                int n = r.read(buf, 0, (int) Math.min(buf.length, left));
                if (n < 0) break;
                out.write(buf, 0, n);
                left -= n;
                lastUse = System.currentTimeMillis();
            }
        }
    }

    private static void head(OutputStream out, int code, String type, long len, String range) throws IOException {
        StringBuilder h = new StringBuilder("HTTP/1.1 ").append(code).append(code < 400 ? " OK" : " Error")
                .append("\r\nConnection: close\r\nCache-Control: no-store\r\n");
        if (type != null) h.append("Content-Type: ").append(type).append("\r\n");
        if (len >= 0 && code != 204) h.append("Content-Length: ").append(len).append("\r\n");
        if (range != null) h.append("Content-Range: ").append(range).append("\r\n");
        out.write(h.append("\r\n").toString().getBytes(StandardCharsets.UTF_8));
    }

    private static void json(OutputStream out, int code, String body) throws IOException {
        byte[] b = body.getBytes(StandardCharsets.UTF_8);
        head(out, code, "application/json; charset=utf-8", b.length, null);
        out.write(b);
    }

    private static void error(OutputStream out, int code, String msg) throws IOException {
        json(out, code, "{\"error\":" + json(msg) + "}");
    }

    static String json(String s) {
        StringBuilder b = new StringBuilder("\"");
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c == '"' || c == '\\') b.append('\\').append(c);
            else if (c < 0x20 || Character.isSurrogate(c)) b.append(String.format(Locale.ROOT, "\\u%04x", (int) c));
            else b.append(c);
        }
        return b.append('"').toString();
    }
}
