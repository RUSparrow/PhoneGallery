package app.phonegallery.phone;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.math.BigInteger;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.security.GeneralSecurityException;
import java.security.KeyFactory;
import java.security.KeyPair;
import java.security.KeyPairGenerator;
import java.security.MessageDigest;
import java.security.Principal;
import java.security.PrivateKey;
import java.security.SecureRandom;
import java.security.Signature;
import java.security.cert.CertificateFactory;
import java.security.cert.X509Certificate;
import java.security.spec.ECGenParameterSpec;
import java.security.spec.PKCS8EncodedKeySpec;
import java.util.Base64;

import javax.net.ssl.KeyManager;
import javax.net.ssl.SSLContext;
import javax.net.ssl.SSLEngine;
import javax.net.ssl.X509ExtendedKeyManager;

/**
 * The phone's permanent TLS key and a self-signed certificate for it. A PC remembers the fingerprint of the
 * certificate when it is paired and from then on talks to nobody else.
 * No Android classes here, so it also runs on a PC in tests.
 */
final class Identity {
    private final PrivateKey key;
    private final X509Certificate cert;

    private Identity(PrivateKey key, X509Certificate cert) {
        this.key = key;
        this.cert = cert;
    }

    static Identity create() throws GeneralSecurityException {
        KeyPairGenerator g = KeyPairGenerator.getInstance("EC");
        g.initialize(new ECGenParameterSpec("secp256r1"));
        KeyPair kp = g.generateKeyPair();
        return new Identity(kp.getPrivate(), parse(selfSigned(kp)));
    }

    /** The text made by {@link #save}. */
    static Identity load(String saved) throws GeneralSecurityException {
        String[] p = saved.split("\\|");
        if (p.length != 2) throw new GeneralSecurityException("damaged identity");
        try {
            PrivateKey k = KeyFactory.getInstance("EC").generatePrivate(new PKCS8EncodedKeySpec(Base64.getDecoder().decode(p[0])));
            return new Identity(k, parse(Base64.getDecoder().decode(p[1])));
        } catch (IllegalArgumentException e) {
            throw new GeneralSecurityException(e);
        }
    }

    String save() throws GeneralSecurityException {
        Base64.Encoder b = Base64.getEncoder();
        return b.encodeToString(key.getEncoded()) + "|" + b.encodeToString(cert.getEncoded());
    }

    /** SHA-256 of the certificate, lower case hex. */
    String fingerprint() throws GeneralSecurityException {
        return hex(MessageDigest.getInstance("SHA-256").digest(cert.getEncoded()));
    }

    SSLContext context() throws GeneralSecurityException {
        SSLContext c = SSLContext.getInstance("TLS");
        c.init(new KeyManager[]{new Keys()}, null, null);
        return c;
    }

    static String hex(byte[] b) {
        StringBuilder s = new StringBuilder();
        for (byte x : b) s.append(Character.forDigit(x >> 4 & 15, 16)).append(Character.forDigit(x & 15, 16));
        return s.toString();
    }

    private static X509Certificate parse(byte[] der) throws GeneralSecurityException {
        return (X509Certificate) CertificateFactory.getInstance("X.509").generateCertificate(new ByteArrayInputStream(der));
    }

    /** One key for every connection. */
    private final class Keys extends X509ExtendedKeyManager {
        private static final String ALIAS = "phone";

        @Override
        public String chooseServerAlias(String type, Principal[] issuers, Socket s) {
            return type != null && type.startsWith("EC") ? ALIAS : null;
        }

        @Override
        public String chooseEngineServerAlias(String type, Principal[] issuers, SSLEngine e) {
            return chooseServerAlias(type, issuers, null);
        }

        @Override
        public String[] getServerAliases(String type, Principal[] issuers) {
            return type != null && type.startsWith("EC") ? new String[]{ALIAS} : null;
        }

        @Override
        public String chooseClientAlias(String[] types, Principal[] issuers, Socket s) {
            return null;
        }

        @Override
        public String[] getClientAliases(String type, Principal[] issuers) {
            return null;
        }

        @Override
        public X509Certificate[] getCertificateChain(String alias) {
            return new X509Certificate[]{cert};
        }

        @Override
        public PrivateKey getPrivateKey(String alias) {
            return key;
        }
    }

    // ------------------------------------------------------------ the certificate itself (Android has no public API for it)
    private static byte[] selfSigned(KeyPair kp) throws GeneralSecurityException {
        byte[] alg = der(0x30, hexBytes("06082a8648ce3d040302")); // ecdsa-with-SHA256
        byte[] name = der(0x30, der(0x31, der(0x30, hexBytes("0603550403"), // CN
                der(0x0c, "PhoneGallery".getBytes(StandardCharsets.US_ASCII)))));
        byte[] dates = der(0x30, der(0x17, "200101000000Z".getBytes(StandardCharsets.US_ASCII)),
                der(0x17, "491231235959Z".getBytes(StandardCharsets.US_ASCII)));
        byte[] serial = new BigInteger(120, new SecureRandom()).add(BigInteger.ONE).toByteArray();
        byte[] tbs = der(0x30, der(0xa0, der(0x02, new byte[]{2})), der(0x02, serial), alg, name, dates, name,
                kp.getPublic().getEncoded());
        Signature s = Signature.getInstance("SHA256withECDSA");
        s.initSign(kp.getPrivate());
        s.update(tbs);
        return der(0x30, tbs, alg, der(0x03, new byte[]{0}, s.sign()));
    }

    private static byte[] der(int tag, byte[]... parts) {
        ByteArrayOutputStream body = new ByteArrayOutputStream();
        for (byte[] p : parts) body.write(p, 0, p.length);
        int n = body.size();
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        out.write(tag);
        if (n >= 256) {
            out.write(0x82);
            out.write(n >> 8);
        } else if (n >= 128) {
            out.write(0x81);
        }
        out.write(n);
        out.write(body.toByteArray(), 0, n);
        return out.toByteArray();
    }

    private static byte[] hexBytes(String s) {
        byte[] b = new byte[s.length() / 2];
        for (int i = 0; i < b.length; i++) b[i] = (byte) Integer.parseInt(s.substring(2 * i, 2 * i + 2), 16);
        return b;
    }
}
