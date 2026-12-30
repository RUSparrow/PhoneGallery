package app.phonegallery.phone;

import android.Manifest;
import android.app.Activity;
import android.app.AlertDialog;
import android.content.ActivityNotFoundException;
import android.content.DialogInterface;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.net.ConnectivityManager;
import android.net.LinkAddress;
import android.net.LinkProperties;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.provider.Settings;
import android.view.Gravity;
import android.view.View;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

import java.net.Inet4Address;
import java.util.Set;

/** One screen: a button, the code for a new PC and the address. */
public final class MainActivity extends Activity {
    private TextView status, code, hint;
    private Button toggle, forget;

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        int pad = dp(24);
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setPadding(pad, pad, pad, pad);
        status = text(box, 20);
        code = text(box, 44);
        code.setLetterSpacing(0.15f);
        code.setGravity(Gravity.CENTER);
        code.setTextIsSelectable(true);
        hint = text(box, 16);
        toggle = button(box);
        toggle.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                press();
            }
        });
        forget = button(box);
        forget.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                askForget();
            }
        });
        ScrollView scroll = new ScrollView(this);
        scroll.addView(box);
        setContentView(scroll);
    }

    private int dp(int n) {
        return Math.round(n * getResources().getDisplayMetrics().density);
    }

    private TextView text(LinearLayout box, int sp) {
        TextView t = new TextView(this);
        t.setTextSize(sp);
        t.setPadding(0, 0, 0, dp(16));
        box.addView(t);
        return t;
    }

    private Button button(LinearLayout box) {
        Button b = new Button(this);
        b.setMinHeight(dp(56));
        box.addView(b);
        return b;
    }

    @Override
    protected void onStart() {
        super.onStart();
        ShareService.listener = new Runnable() {
            @Override
            public void run() {
                show();
            }
        };
        show();
    }

    @Override
    protected void onResume() {
        super.onResume();
        show(); // back from the settings page
    }

    @Override
    protected void onStop() {
        super.onStop();
        ShareService.listener = null;
    }

    private void press() {
        if (ShareService.running != null) {
            stopService(new Intent(this, ShareService.class));
        } else if (!Environment.isExternalStorageManager()) {
            try {
                startActivity(new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, Uri.parse("package:" + getPackageName())));
            } catch (ActivityNotFoundException e) {
                startActivity(new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION));
            }
        } else {
            if (Build.VERSION.SDK_INT >= 33
                    && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
                requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, 1); // works without it too
            }
            startForegroundService(new Intent(this, ShareService.class));
        }
    }

    private void askForget() {
        new AlertDialog.Builder(this)
                .setMessage("Отвязать все компьютеры? Чтобы подключиться снова, понадобится новый код.")
                .setPositiveButton("Отвязать", new DialogInterface.OnClickListener() {
                    @Override
                    public void onClick(DialogInterface d, int which) {
                        ShareService.forgetPcs(MainActivity.this);
                        show();
                    }
                })
                .setNegativeButton("Отмена", null)
                .show();
    }

    private void show() {
        ShareService s = ShareService.running;
        Set<String> pcs = ShareService.pcs(this);
        code.setVisibility(s != null ? View.VISIBLE : View.GONE);
        if (s != null) {
            status.setText("Галерея открыта для компьютера");
            String c = s.code();
            code.setText(c.length() == 6 ? c.substring(0, 3) + " " + c.substring(3) : c);
            String ip = wifiAddress();
            hint.setText("В PhoneGallery на компьютере нажмите «Wi-Fi», выберите этот телефон и введите код. "
                    + "Уже подключённый компьютер найдёт телефон сам, код ему не нужен.\n\n"
                    + (ip == null ? "Телефон не подключён к Wi-Fi." : "Адрес телефона: " + ip)
                    + "\n\nФото передаются в зашифрованном виде и только подключённым компьютерам.");
            toggle.setText("Выключить");
        } else if (!Environment.isExternalStorageManager()) {
            status.setText("Нужен доступ к фото и видео");
            hint.setText("Нажмите кнопку и включите «Разрешить доступ ко всем файлам», затем вернитесь сюда. "
                    + "Приложение показывает компьютеру только фото и видео.");
            toggle.setText("Открыть настройку");
        } else {
            status.setText("Доступ выключен");
            hint.setText(ShareService.lastError != null ? ShareService.lastError
                    : "Включите, чтобы смотреть галерею телефона на компьютере в той же сети Wi-Fi.");
            toggle.setText("Включить");
        }
        StringBuilder names = new StringBuilder();
        for (String p : pcs) names.append(names.length() > 0 ? ", " : "").append(p.substring(p.indexOf('|') + 1));
        forget.setVisibility(pcs.isEmpty() ? View.GONE : View.VISIBLE);
        forget.setText("Отвязать: " + names);
    }

    private String wifiAddress() {
        ConnectivityManager cm = getSystemService(ConnectivityManager.class);
        for (Network n : cm.getAllNetworks()) {
            NetworkCapabilities nc = cm.getNetworkCapabilities(n);
            LinkProperties lp = cm.getLinkProperties(n);
            if (nc == null || lp == null || !nc.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
                    || nc.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) continue;
            for (LinkAddress a : lp.getLinkAddresses()) {
                if (a.getAddress() instanceof Inet4Address) return a.getAddress().getHostAddress();
            }
        }
        return null;
    }
}
