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
import java.security.GeneralSecurityException;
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

import javax.crypto.Mac;
import javax.crypto.spec.SecretKeySpec;
import javax.net.ssl.SSLServerSocket;

/**
 * What the PC talks to: a small HTTPS server (TLS 1.3, see Identity) plus an answer to "is there a phone here?" broadcasts.
 * No Android classes here, so it also runs on a PC in tests (android/test/DesktopPhone.java).
 *
 * <pre>
 * GET  /hello                      who is it (no access needed)
 * POST /pair?pc=name               a permanent key for a PC that knows the code from the phone's screen, see below
 * GET  /check                      200 if the key is good
 * GET  /list[?trashed=1]           one JSON object per line: {"dir"} while walking, {"id","s","m"} per file, {"end"}
 * GET  /thumb?id=                  JPEG, or 204
 * GET  /file?id=                   the file, supports Range
 * POST /change?id=&size=&mode=     trash | restore | forever; answers with the new id, null when deleted for good
 * </pre>
 * Everything but /hello and /pair needs "Authorization: Bearer <key>".
 *
 * Pairing. The PC does not know the phone's certificate yet, so the code must prove both sides to each other without
 * being sent: anybody in the network can answer in the phone's place. It works like Bluetooth's "passkey entry".
 * After the headers of the answer both sides exchange lines, for each of the 20 bits of the code, from the lowest:
 * <pre>
 * PC     proof(nonce1, "pc", bit)       proof = HMAC-SHA256(nonce, "who:bit number:bit:fingerprint of the certificate")
 * phone  proof(nonce2, "phone", bit)
 * PC     nonce1                         the phone checks the PC's proof
 * phone  nonce2                         the PC checks the phone's proof
 * </pre>
 * and at the end the phone sends {"id","name","key"}. Instead of any line the phone may send {"error"}. Somebody who
 * does not know the code has to guess every bit before seeing it, and learns only the bits up to the first wrong guess.
 * So a code is good for one try: the phone shows a new one, and the PC does not use a failed one again.
 */
final class Server {
    static final int PORT = 8767;
    static final String ASK = "PHONEGALLERY?";
    private static final int MAX_TRIES = 5;
    static final int CODE_BITS = 20;
    private static final long PAIR_MS = 20_000;
    private static final long BLOCK_MS = 30_000;

    /** What differs between a real phone and a test. */
    interface Host {
        String id();

        String name();

        String version();

        Identity identity() throws GeneralSecurityException;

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
    private String fingerprint;
    private DatagramSocket udp;
    private volatile boolean stopped;
    private volatile long lastUse = System.currentTimeMillis();
    private String code;
    private int tries;
    private long blockedUntil;
    private boolean pairing;

    Server(Host host) {
        this.host = host;
        newCode();
    }

    void start(int port) throws IOException {
        try {
            Identity me = host.identity();
            fingerprint = me.fingerprint();
            SSLServerSocket s = (SSLServerSocket) me.context().getServerSocketFactory().createServerSocket();
            s.setEnabledProtocols(new String[]{"TLSv1.3"});
            tcp = s;
        } catch (GeneralSecurityException e) {
            throw new IOException(e);
        }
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
                + ",\"version\":" + json(host.version()) + ",\"port\":" + tcp.getLocalPort() + ",\"tls\":true}";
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
                handle(s, in, req[0], req[1], headers, out);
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

    private void handle(Socket s, InputStream in, String method, String url, Map<String, String> headers, OutputStream out) throws IOException {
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
            pair(s, in, q.get("pc"), out);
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

    private void pair(Socket s, InputStream in, String pc, OutputStream out) throws IOException {
        String secret;
        synchronized (this) {
            if (System.currentTimeMillis() < blockedUntil) {
                error(out, 429, "Слишком много неверных кодов. Подождите полминуты и введите новый код с телефона.");
                return;
            }
            if (pairing) { // several tries at once would tell more about one code than one try may
                error(out, 429, "К телефону уже подключается другой компьютер. Попробуйте ещё раз.");
                return;
            }
            pairing = true;
            secret = code;
        }
        String key = null;
        boolean used = false;
        try {
            head(out, 200, "application/x-ndjson; charset=utf-8", -1, null);
            out.flush();
            long end = System.currentTimeMillis() + PAIR_MS;
            boolean ok = true;
            int bits = Integer.parseInt(secret);
            for (int i = 0; ok && i < CODE_BITS; i++) {
                int bit = bits >> i & 1;
                String theirs = pairLine(s, in, end);
                String nonce = nonce();
                sendLine(out, proof(nonce, "phone", i, bit, fingerprint));
                String opened = pairLine(s, in, end);
                used = true;
                ok = same(proof(opened, "pc", i, bit, fingerprint), theirs);
                if (ok) sendLine(out, nonce);
            }
            if (ok) key = nonce();
        } finally {
            synchronized (this) {
                pairing = false;
                if (used) newCode(); // one code, one try
                if (key != null) {
                    tries = 0;
                    pc = pc == null || pc.trim().isEmpty() ? "Компьютер" : pc.trim().replaceAll("\\p{Cntrl}", " ");
                    host.addPc(pc.length() > 60 ? pc.substring(0, 60) : pc, key);
                } else if (used && ++tries >= MAX_TRIES) {
                    tries = 0;
                    blockedUntil = System.currentTimeMillis() + BLOCK_MS;
                }
            }
            if (used) host.changed();
        }
        sendLine(out, key == null ? "{\"error\":" + json("Неверный код. На телефоне уже новый, введите его.") + "}"
                : "{\"id\":" + json(host.id()) + ",\"name\":" + json(host.name()) + ",\"key\":" + json(key) + "}");
    }

    private static String pairLine(Socket s, InputStream in, long end) throws IOException {
        long left = end - System.currentTimeMillis();
        if (left <= 0) throw new IOException("pairing takes too long");
        s.setSoTimeout((int) left);
        String l = readLine(in);
        if (l == null) throw new IOException("the PC went away");
        return l;
    }

    private static void sendLine(OutputStream out, String l) throws IOException {
        out.write((l + "\n").getBytes(StandardCharsets.UTF_8));
        out.flush();
    }

    private String nonce() {
        byte[] b = new byte[32];
        random.nextBytes(b);
        return Identity.hex(b);
    }

    static String proof(String nonce, String who, int i, int bit, String fingerprint) throws IOException {
        if (nonce.length() != 64) throw new IOException("bad nonce");
        try {
            Mac m = Mac.getInstance("HmacSHA256");
            m.init(new SecretKeySpec(nonce.getBytes(StandardCharsets.UTF_8), "HmacSHA256"));
            return Identity.hex(m.doFinal((who + ":" + i + ":" + bit + ":" + fingerprint).getBytes(StandardCharsets.UTF_8)));
        } catch (GeneralSecurityException e) {
            throw new IOException(e);
        }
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
