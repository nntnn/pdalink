package dev.pdalink.prototype;

import com.google.zxing.BarcodeFormat;
import com.google.zxing.Result;
import com.google.zxing.client.result.WifiParsedResult;
import com.google.zxing.client.result.WifiResultParser;

import org.junit.Test;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotNull;

public class ClientlessWifiQrTest {
    @Test
    public void encodesStandardWifiJoinPayload() {
        assertEquals("WIFI:T:WPA;S:DIRECT-PD-PdaLink-Test01;P:test-password;;",
                ClientlessWifiQr.encode("DIRECT-PD-PdaLink-Test01", "test-password"));
    }

    @Test
    public void usesSaeForWpa3OnlyAndWpaForTransitionMode() {
        assertEquals("WIFI:T:SAE;S:Hotspot;P:test-password;;",
                ClientlessWifiQr.encode("Hotspot", "test-password", "WPA3-SAE"));
        assertEquals("WIFI:T:WPA;S:Hotspot;P:test-password;;",
                ClientlessWifiQr.encode("Hotspot", "test-password", "WPA2/WPA3 transition"));
    }

    @Test
    public void parserRecoversSpecialCharactersInCredentials() {
        String ssid = "DIRECT-망:;\\,\"";
        String passphrase = "test:;\\,\"password";
        String payload = ClientlessWifiQr.encode(ssid, passphrase);
        WifiParsedResult parsed = new WifiResultParser().parse(
                new Result(payload, null, null, BarcodeFormat.QR_CODE));
        assertNotNull(parsed);
        assertEquals("WPA", parsed.getNetworkEncryption());
        assertEquals(ssid, parsed.getSsid());
        assertEquals(passphrase, parsed.getPassword());
    }
}
