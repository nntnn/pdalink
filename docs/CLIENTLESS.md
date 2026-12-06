# 다른 기기에서 PdaLink에 연결하기

공유하는 Android 폰에서 PdaLink를 엽니다. **다른 기기 연결 (앱 없이)**을 선택합니다. Wi-Fi Direct가 꺼져 있으면 **Wi-Fi Direct 시작**을 누르고 요청하는 권한을 허용합니다. **1. Wi-Fi 연결**에 QR이 나타나면 연결할 기기에서 스캔합니다. 카메라로 QR을 읽을 수 없는 기기에서는 Wi-Fi 목록에서 화면의 `DIRECT-*`를 고르고 공유 폰의 **Overview → Wi-Fi → Password → Show**에서 암호를 확인해 입력합니다. Wi-Fi QR에도 암호가 들어 있습니다.

Wi-Fi Direct에 처음 연결하거나 다시 연결할 때는 S21 화면을 한 번 켜 주세요. 이미 연결된 기기는 화면이 꺼져도 계속 쓸 수 있습니다.

## WireGuard (모든 앱)

WireGuard는 Wi-Fi Direct에 연결한 기기의 TCP·UDP 인터넷 트래픽과 DNS를 공유 폰을 통해 전달합니다. 공유 폰에는 Android 10 이상이 필요합니다. 연결할 iPhone·iPad는 App Store, Android는 Google Play에서 공식 **WireGuard** 앱을 설치합니다. Windows, macOS, Linux용 공식 클라이언트도 사용할 수 있습니다. [WireGuard 설치](https://www.wireguard.com/install/)

1. 연결 기기에서 **Wi-Fi 연결 QR**을 스캔하고 같은 `DIRECT-*`에 가입합니다. **인터넷 연결 없이 사용** 또는 **연결 유지**가 표시되면 선택합니다. 이 Wi-Fi에 저장했던 HTTP 프록시는 끕니다.
2. 공유 폰의 **WireGuard (모든 앱) → 기기 추가**를 눌러 기기 이름을 저장하고 목록에서 그 기기를 선택합니다. **연결 QR 표시**를 누릅니다. 연결 기기의 WireGuard 앱에서 **+ → QR 코드로 터널 만들기**를 선택해 읽습니다. 카메라를 사용할 수 없으면 공유 폰에서 **설정 파일 저장**으로 만든 `.conf`를 신뢰하는 경로를 통해 연결 기기로 보내고 WireGuard에 가져옵니다.
3. 터널 이름을 정하고 스위치를 켭니다. Safari 또는 다른 브라우저에서 HTTPS 페이지를 연 뒤 YouTube 앱에서 영상 재생과 탐색을 확인합니다. 공유 폰의 기기 목록에서 해당 기기를 누르면 최근 핸드셰이크 시각과 송수신 바이트를 확인할 수 있습니다.
4. 기기를 잃어버리거나 설정 파일이 유출되면 공유 폰의 기기 메뉴에서 **등록 취소**를 누릅니다. 이 기기의 기존 터널과 이후 접속 권한이 종료됩니다. QR과 `.conf`에는 해당 기기의 개인 키가 들어 있습니다.

### 터널 자동 켜기·끄기 (권장 · 한 번만 설정)

- **iPhone/iPad**에서는 QR로 터널을 추가한 뒤 WireGuard 앱에서 **터널 → 편집 → 주문형 활성화(On-Demand) → Wi-Fi 켜기 → 특정 SSID만**을 선택합니다. 공유 폰의 **WireGuard (모든 앱)**에 표시되는 현재 Direct SSID를 추가합니다. 이미 Direct Wi-Fi에 가입했다면 연결된 SSID를 바로 추가할 수 있습니다. **셀룰러**를 끈 뒤 **저장**합니다. 공유 폰에서 **SSID 복사**를 누르면 폰의 클립보드에 현재 SSID가 복사됩니다. Direct Wi-Fi에 연결되면 터널이 자동으로 켜지고, 다른 곳에서는 꺼집니다. [WireGuard iOS 편집 화면](https://github.com/WireGuard/wireguard-apple/blob/master/Sources/WireGuardApp/UI/iOS/ViewController/TunnelEditTableViewController.swift)
- **Android**의 공식 WireGuard 앱에는 SSID별 자동 설정이 없습니다. Direct Wi-Fi에 연결한 뒤 터널을 직접 켭니다. [WireGuard Android 설정](https://github.com/WireGuard/wireguard-android/blob/master/ui/src/main/res/xml/preferences.xml)

연결 QR에는 자동 설정이 포함되지 않습니다. Wi-Fi Direct 자격 증명을 새로 만들기 전까지 SSID는 그대로 유지됩니다.

공유 폰의 알림이나 연결 화면에 **WireGuard 꺼짐** 힌트가 보이면 해당 기기의 터널을 확인합니다. 프록시 경로로는 웹 페이지가 열려도 영상이나 일부 앱이 작동하지 않을 수 있습니다.

서버는 Wi-Fi Direct 그룹 IPv4의 UDP 51820을 사용합니다. 터널의 기본 경로는 IPv4·IPv6, MTU는 1400입니다. 실제 IPv6 인터넷 접속에는 공유 폰에서 사용 가능한 IPv6 상류망이 필요합니다. Wi-Fi Direct 연결이 끊기면 같은 그룹에 다시 가입한 뒤 터널이 복구됩니다. 공유 폰의 그룹이 정지한 동안에는 터널을 끄거나 Wi-Fi Direct를 다시 시작합니다.

## PAC 프록시 (추가 앱 없이)

Wi-Fi에 가입한 뒤 아래에서 기기에 맞는 프록시 설정을 한 번 저장합니다.

| 설정 | 값 |
| --- | --- |
| 자동 프록시 구성(PAC) URL | `http://192.168.49.1:8001/proxy.pac` |
| 수동 프록시 서버 | `192.168.49.1` |
| 수동 프록시 포트 | `8001` |
| 프록시 인증 | 끔 |

**PAC 프록시 (추가 앱 없이)**의 PAC URL QR은 주소를 다른 기기로 옮길 때 씁니다. 스캔해 얻은 주소를 운영체제의 프록시 URL 칸에 붙여넣습니다. **PAC URL 복사**를 누르면 공유 폰의 클립보드에 주소가 복사됩니다.

### iPhone · iPad

1. 기본 카메라로 **Wi-Fi 연결 QR**을 스캔하고 가입 알림을 탭합니다. **설정 → Wi-Fi**에서 `DIRECT-*` 옆 체크 표시를 확인합니다.
2. 네트워크 오른쪽 **ⓘ → HTTP 프록시 → 프록시 구성 → 자동**에서 위 PAC URL을 입력하고 **저장**을 탭합니다. 수동 설정이 필요하면 같은 메뉴에서 **수동**을 선택해 **서버**와 **포트**를 입력하고 **인증**은 끈 상태로 저장합니다.
3. **자동 연결**이 켜져 있는지 확인하고 Safari에서 `https://example.com`을 엽니다. 첫 가입 때 인터넷 연결 경고와 선택지가 뜨면 **인터넷 연결 없이 사용**을 선택해 Wi-Fi 연결을 유지한 뒤 프록시를 저장합니다. [Apple의 캡티브 Wi-Fi 안내](https://support.apple.com/ko-kr/102554)
4. 프록시는 해당 Wi-Fi 네트워크에 저장됩니다. 이후 같은 `DIRECT-*`에 자동 연결되면 저장한 프록시가 다시 적용됩니다. 기기가 다른 저장 네트워크를 우선할 수 있고, 기기 재시작 후에는 한 번 잠금을 풀어야 저장한 Wi-Fi에 자동 연결할 수 있습니다. [Apple의 자동 연결 기준](https://support.apple.com/en-la/102169)

### Android

1. 카메라 또는 **설정 → Wi-Fi**의 QR 스캐너로 **Wi-Fi 연결 QR**을 스캔해 가입합니다. 삼성에서는 **설정 → 연결 → Wi-Fi**에서 `DIRECT-*` 옆 톱니바퀴를 누릅니다. Pixel에서는 **설정 → 네트워크 및 인터넷 → 인터넷**에서 네트워크를 선택합니다.
2. **수정** 또는 **더 보기 → 고급 옵션 → 프록시**에서 **자동 구성**을 고르고 PAC URL을 넣어 저장합니다. 자동 구성 항목이 없으면 **수동**으로 바꿔 호스트 이름과 포트를 넣어 저장합니다. [Pixel 프록시 설정](https://support.google.com/pixelphone/answer/9655181?hl=en) · [Galaxy Wi-Fi 설정](https://www.samsung.com/us/support/answer/ANS10002546/)
3. **인터넷에 연결할 수 없음**이 뜨면 **연결 유지**를 선택하고 저장된 네트워크에서 **자동 연결**을 켭니다. 프록시를 지원하는 브라우저에서 `https://example.com`을 엽니다. 경고 문구와 자동 연결 동작은 제조사와 OS 버전에 따라 달라집니다. [Android의 Wi-Fi 선택 기준](https://source.android.com/docs/core/connect/wifi-network-selection)

### Windows 10 · 11

1. 작업 표시줄의 Wi-Fi 목록에서 `DIRECT-*`를 선택하고 **자동으로 연결**을 체크한 뒤 가입합니다. 카메라 앱에 바코드 모드가 있으면 Wi-Fi QR을 스캔해 가입할 수도 있습니다. [Windows Wi-Fi 연결](https://support.microsoft.com/en-us/windows/experience/connectivity-networking/connect-to-a-wi-fi-network-in-windows)
2. **설정 → 네트워크 및 인터넷 → 프록시 → 설치 스크립트 사용**에서 스크립트를 켜고 **스크립트 주소**에 PAC URL을 입력해 저장합니다. 수동 프록시는 같은 화면에서 IP 주소와 포트를 설정합니다. [Windows 프록시 설정](https://support.microsoft.com/ko-kr/windows/experience/connectivity-networking/use-a-proxy-server-in-windows)
3. Edge에서 `https://example.com`을 엽니다. 다른 네트워크로 전환할 때는 기존 프록시 설정을 복원합니다. Windows 프록시 설정은 다른 Wi-Fi 및 이더넷에도 적용됩니다.

### Linux (GNOME)

1. **설정 → Wi-Fi**에서 `DIRECT-*`에 가입하고 해당 프로필의 **자동으로 연결**을 켭니다.
2. **설정 → 네트워크 → 네트워크 프록시 → 자동**에서 구성 URL에 PAC URL을 입력합니다. 수동 설정을 쓰면 HTTP와 HTTPS 프록시 칸 양쪽에 같은 IP 주소와 포트를 넣습니다. [GNOME 프록시 설정](https://help.gnome.org/gnome-help/net-proxy.html.ko)
3. 시스템 프록시를 사용하는 브라우저에서 `https://example.com`을 엽니다. 다른 데스크톱에서는 해당 데스크톱이나 브라우저의 프록시 메뉴를 사용합니다. 연결을 마치면 이전 데스크톱 프록시 설정을 복원합니다.

### PAC 사용 범위와 문제 해결

- 프록시를 따르는 앱의 HTTP와 HTTPS 요청에 적용됩니다. UDP, QUIC(HTTP/3), ping과 프록시를 무시하는 앱의 트래픽은 전달되지 않습니다. HTTPS는 암호화 상태로 전달됩니다.
- PAC는 사설·루프백·링크 로컬 IP, 점이 없는 이름, `.local`·`.lan`·`.localhost`·`.home.arpa` 이름에 직접 연결하도록 지정합니다. 해당 이름으로 직접 접속하려면 클라이언트가 그 이름을 해석할 수 있어야 합니다.
- 실측한 S21+는 DHCP로 `192.168.49.1`을 DNS 서버로 알렸지만, 해당 주소는 공개 도메인 질의에 `REFUSED`로 응답했습니다. 숫자 IP에서 PAC를 내려받고 공개 도메인을 폰의 HTTP 프록시에서 해석하는 경로에는 별도 DNS 응답기가 필요하지 않습니다. OS의 직접 인터넷 확인이나 프록시를 따르지 않는 앱은 여전히 실패할 수 있습니다.
- Wi-Fi 가입 QR은 Wi-Fi 이름과 암호를 전달합니다. 프록시 URL은 Wi-Fi의 설정 화면에서 별도로 저장합니다. Android Wi-Fi Direct의 공개 API로는 그룹 DHCP에 WPAD 옵션 252를 추가할 수 없습니다. [Wi-Fi Direct 그룹 설정 API](https://developer.android.com/reference/android/net/wifi/p2p/WifiP2pConfig.Builder)
- OS에 인터넷 경고가 남으면 프록시를 따르는 브라우저로 HTTPS 페이지를 확인합니다. 실패하면 공유 폰의 인터넷 연결과 PdaLink 화면의 준비 상태, 클라이언트의 Wi-Fi 연결 및 프록시 URL을 확인합니다.
- `DIRECT-*`가 보이지 않으면 공유 폰의 Wi-Fi Direct 대역을 **2.4 GHz**로 바꿔 다시 확인합니다. 기존 네트워크 자격증명을 명시적으로 재설정한 경우 새 Wi-Fi QR로 가입합니다. [Wi-Fi Direct 자격증명과 대역](WIFI_DIRECT_FIXED_GROUP.md)
