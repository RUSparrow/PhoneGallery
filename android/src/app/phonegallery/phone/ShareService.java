package app.phonegallery.phone;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.graphics.Bitmap;
import android.media.ThumbnailUtils;
import android.net.wifi.WifiManager;
import android.os.Environment;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.os.storage.StorageManager;
import android.os.storage.StorageVolume;
import android.provider.Settings;
import android.util.Size;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.security.GeneralSecurityException;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.UUID;

/** Keeps the server alive while the screen is off. Runs only after the button in the app was pressed. */
public final class ShareService extends Service implements Server.Host {
    static final String STOP = "stop";
    private static final long IDLE_MS = 30 * 60_000L;

    /** For the screen of the app: the running service, or null. */
    static volatile ShareService running;
    static volatile String lastError;
    /** Called on the main thread when there is something new to show. */
    static Runnable listener;

    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    private Server server;
    private PowerManager.WakeLock cpu;
    private WifiManager.WifiLock wifi;
    private WifiManager.MulticastLock multicast;

    private final Runnable idle = new Runnable() {
        @Override
        public void run() {
            if (server == null) return;
            if (System.currentTimeMillis() - server.lastUse() > IDLE_MS) stopSelf();
            else MAIN.postDelayed(this, 60_000);
        }
    };

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        startForeground(1, notification());
        if (intent == null || STOP.equals(intent.getAction())) {
            stopSelf();
        } else if (server == null) {
            begin();
        }
        return START_NOT_STICKY;
    }

    private void begin() {
        lastError = null;
        Server s = new Server(this);
        try {
            s.start(Server.PORT);
        } catch (IOException e) {
            lastError = "Не удалось включить доступ: " + e.getMessage();
            stopSelf();
            changed();
            return;
        }
        server = s;
        running = this;
        cpu = getSystemService(PowerManager.class).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "PhoneGallery:share");
        cpu.acquire();
        WifiManager wm = getApplicationContext().getSystemService(WifiManager.class);
        wifi = wm.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "PhoneGallery");
        wifi.acquire();
        multicast = wm.createMulticastLock("PhoneGallery"); // without it broadcasts from the PC may be dropped
        multicast.acquire();
        MAIN.postDelayed(idle, 60_000);
        changed();
    }

    @Override
    public void onDestroy() {
        MAIN.removeCallbacks(idle);
        running = null;
        if (server != null) {
            server.stop();
            server = null;
            cpu.release();
            wifi.release();
            multicast.release();
        }
        changed();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    private Notification notification() {
        NotificationManager nm = getSystemService(NotificationManager.class);
        nm.createNotificationChannel(new NotificationChannel("share", "Доступ с компьютера", NotificationManager.IMPORTANCE_LOW));
        PendingIntent open = PendingIntent.getActivity(this, 0, new Intent(this, MainActivity.class), PendingIntent.FLAG_IMMUTABLE);
        PendingIntent stop = PendingIntent.getService(this, 1, new Intent(this, ShareService.class).setAction(STOP), PendingIntent.FLAG_IMMUTABLE);
        return new Notification.Builder(this, "share")
                .setSmallIcon(R.drawable.ic_note)
                .setContentTitle("Галерея доступна компьютеру")
                .setContentText("Выключится сама через 30 минут без дела")
                .setContentIntent(open)
                .setOngoing(true)
                .addAction(new Notification.Action.Builder(null, "Выключить", stop).build())
                .build();
    }

    String code() {
        Server s = server;
        return s == null ? "" : s.code();
    }

    // ------------------------------------------------------------ paired PCs
    static SharedPreferences prefs(Context c) {
        return c.getSharedPreferences("phone", MODE_PRIVATE);
    }

    /** Entries are "key|name of the PC". */
    static Set<String> pcs(Context c) {
        return new HashSet<>(prefs(c).getStringSet("pcs", new HashSet<String>()));
    }

    static void forgetPcs(Context c) {
        prefs(c).edit().remove("pcs").apply();
    }

    @Override
    public boolean knownKey(String key) {
        boolean ok = false;
        for (String p : pcs(this)) ok |= Server.same(p.substring(0, p.indexOf('|')), key);
        return ok;
    }

    @Override
    public synchronized void addPc(String pc, String key) {
        Set<String> all = pcs(this);
        for (String p : new ArrayList<>(all)) {
            if (p.substring(p.indexOf('|') + 1).equals(pc)) all.remove(p); // the same PC paired again
        }
        all.add(key + "|" + pc);
        prefs(this).edit().putStringSet("pcs", all).apply();
    }

    // ------------------------------------------------------------ Server.Host
    @Override
    public synchronized String id() {
        String id = prefs(this).getString("id", null);
        if (id == null) {
            id = UUID.randomUUID().toString();
            prefs(this).edit().putString("id", id).apply();
        }
        return id;
    }

    /** Kept in the app's private storage, like the keys of the PCs. */
    @Override
    public synchronized Identity identity() throws GeneralSecurityException {
        String saved = prefs(this).getString("identity", null);
        if (saved != null) {
            try {
                return Identity.load(saved);
            } catch (GeneralSecurityException e) {
                e.printStackTrace(); // damaged: PCs will have to be paired again
            }
        }
        Identity me = Identity.create();
        prefs(this).edit().putString("identity", me.save()).apply();
        return me;
    }

    @Override
    public String name() {
        String n = Settings.Global.getString(getContentResolver(), Settings.Global.DEVICE_NAME);
        return n == null || n.isEmpty() ? android.os.Build.MODEL : n;
    }

    @Override
    public String version() {
        try {
            return getPackageManager().getPackageInfo(getPackageName(), 0).versionName;
        } catch (android.content.pm.PackageManager.NameNotFoundException e) {
            return "";
        }
    }

    @Override
    public MediaFiles files() {
        List<File> roots = new ArrayList<>();
        for (StorageVolume v : getSystemService(StorageManager.class).getStorageVolumes()) {
            File d = v.getDirectory(); // null when the card is not mounted
            if (d == null) continue;
            if (v.isPrimary()) roots.add(0, d);
            else roots.add(d);
        }
        if (roots.isEmpty()) roots.add(Environment.getExternalStorageDirectory());
        return new MediaFiles(roots);
    }

    @Override
    public byte[] thumb(File f) {
        String name = f.getName();
        String orig = MediaFiles.originalName(name);
        try {
            Size size = new Size(400, 400);
            Bitmap b = MediaFiles.isVideo(orig == null ? name : orig)
                    ? ThumbnailUtils.createVideoThumbnail(f, size, null)
                    : ThumbnailUtils.createImageThumbnail(f, size, null);
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            boolean ok = b.compress(Bitmap.CompressFormat.JPEG, 85, out);
            b.recycle();
            return ok ? out.toByteArray() : null;
        } catch (IOException | RuntimeException | OutOfMemoryError e) {
            return null; // broken file or a format this phone cannot decode
        }
    }

    @Override
    public void changed() {
        MAIN.post(new Runnable() {
            @Override
            public void run() {
                if (listener != null) listener.run();
            }
        });
    }
}
