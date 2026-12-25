"""Собирает static/PhoneGallery.apk без Android Studio и Gradle.

Нужны Ubuntu/Debian с пакетами:
    apt install default-jdk-headless aapt dalvik-exchange zipalign apksigner

    python android/build.py ПАПКА_С_КЛЮЧОМ

В папке лежат release.jks и password.txt. Если их нет, создаётся новый ключ. Ключ терять нельзя:
обновление, подписанное другим ключом, Android не поставит, пока старое приложение не удалят.
Поэтому ключ хранится отдельно и в репозиторий не попадает.
"""
import hashlib
import os
import secrets
import shutil
import subprocess
import sys
import tempfile
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.join(HERE, "..", "static", "PhoneGallery.apk")
CACHE = os.path.join(os.path.expanduser("~"), ".cache", "phonegallery-android")
# Классы и ресурсы Android 14, нужны только для компиляции
V = "14-robolectric-10818077"
ANDROID_URL = ("https://maven-central.storage-download.googleapis.com/maven2/org/robolectric/android-all/"
               f"{V}/android-all-{V}.jar")
ANDROID_SHA256 = "6be2218c6a53fe3c57bc22ebdc723edcb7270a8a6f187545708aa5c0ed813977"


def run(*cmd):
    subprocess.run(cmd, check=True)


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for ch in iter(lambda: f.read(1 << 20), b""):
            h.update(ch)
    return h.hexdigest()


def android_jar():
    path = os.path.join(CACHE, f"android-all-{V}.jar")
    if not os.path.exists(path):
        os.makedirs(CACHE, exist_ok=True)
        urllib.request.urlretrieve(ANDROID_URL, path + ".part")
        os.replace(path + ".part", path)
    if sha256(path) != ANDROID_SHA256:
        sys.exit(f"{path}: контрольная сумма не совпала, удалите файл и запустите ещё раз")
    return path


def signing_key(folder):
    jks, pw = os.path.join(folder, "release.jks"), os.path.join(folder, "password.txt")
    if os.path.exists(jks) != os.path.exists(pw):
        sys.exit(f"В {folder} должны лежать оба файла: release.jks и password.txt")
    if not os.path.exists(jks):
        os.makedirs(folder, exist_ok=True)
        with open(pw, "w") as f:
            f.write(secrets.token_hex(16))
        run("keytool", "-genkeypair", "-keystore", jks, "-storepass:file", pw, "-alias", "phonegallery",
            "-keyalg", "RSA", "-keysize", "3072", "-validity", "20000", "-dname", "CN=PhoneGallery")
        print("создан новый ключ подписи в", folder)
    return jks, pw


def sources(folder):
    return [os.path.join(d, f) for d, _, fs in os.walk(folder) for f in fs if f.endswith(".java")]


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    jar = android_jar()
    jks, pw = signing_key(sys.argv[1])
    with tempfile.TemporaryDirectory() as tmp:
        gen, classes = os.path.join(tmp, "gen"), os.path.join(tmp, "classes")
        os.makedirs(gen)
        os.makedirs(classes)
        raw, aligned = os.path.join(tmp, "raw.apk"), os.path.join(tmp, "aligned.apk")
        run("aapt", "package", "-f", "-m", "-J", gen, "-M", os.path.join(HERE, "AndroidManifest.xml"),
            "-S", os.path.join(HERE, "res"), "-I", jar, "-F", raw)
        # Java 8 и без лямбд: новее dx не понимает
        run("javac", "-nowarn", "-Xlint:-options", "-encoding", "UTF-8", "--release", "8",
            "-cp", jar, "-d", classes, *sources(os.path.join(HERE, "src")), *sources(gen))
        run("dalvik-exchange", "--dex", "--min-sdk-version=26", "--output=" + os.path.join(tmp, "classes.dex"), classes)
        subprocess.run(["aapt", "add", raw, "classes.dex"], check=True, cwd=tmp, stdout=subprocess.DEVNULL)
        run("zipalign", "-f", "4", raw, aligned)
        run("apksigner", "sign", "--ks", jks, "--ks-pass", "file:" + pw, "--v4-signing-enabled", "false", aligned)
        run("apksigner", "verify", "--min-sdk-version", "30", aligned)
        shutil.copyfile(aligned, OUT)
    print("готово:", os.path.normpath(OUT), os.path.getsize(OUT), "байт")


if __name__ == "__main__":
    main()
