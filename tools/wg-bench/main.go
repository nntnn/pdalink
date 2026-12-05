package main

import (
	"bufio"
	"bytes"
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"crypto/sha256"
	"crypto/tls"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptrace"
	"net/netip"
	"net/url"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"golang.zx2c4.com/wireguard/conn"
	"golang.zx2c4.com/wireguard/device"
	"golang.zx2c4.com/wireguard/tun/netstack"
)

const (
	directEndpoint     = "192.168.49.1:51820"
	pacProxy           = "http://192.168.49.1:8001"
	maxTestBytes       = 100_000_000
	transferTimeout    = 150 * time.Second
	controlIdleTimeout = transferTimeout + 30*time.Second
)

type command struct {
	Action          string `json:"action"`
	ServerPublicKey string `json:"server_public_key"`
	Endpoint        string `json:"endpoint"`
	IPv4            string `json:"ipv4"`
	IPv6            string `json:"ipv6"`
	Path            string `json:"path"`
	Workload        string `json:"workload"`
	URL             string `json:"url"`
	Bytes           int64  `json:"bytes"`
	OriginIPv4      string `json:"origin_ipv4"`
}

type streamResult struct {
	HTTPStatus     int     `json:"http_status"`
	Bytes          int64   `json:"bytes"`
	ElapsedSeconds float64 `json:"elapsed_seconds"`
	Error          string  `json:"error,omitempty"`
}

func peerAddress(raw string, bits int, subnet netip.Prefix) (netip.Addr, error) {
	address := netip.Addr{}
	prefix, err := netip.ParsePrefix(raw)
	if err != nil || prefix.Bits() != bits || !subnet.Contains(prefix.Addr()) {
		return address, errors.New("invalid assigned peer address")
	}
	return prefix.Addr(), nil
}

func configure(key *ecdh.PrivateKey, req command) (*device.Device, *netstack.Net, string, error) {
	if req.Endpoint != directEndpoint {
		return nil, nil, "", errors.New("invalid Direct endpoint")
	}
	ipv4, err := peerAddress(req.IPv4, 32, netip.MustParsePrefix("10.66.0.0/24"))
	if err != nil {
		return nil, nil, "", err
	}
	ipv6, err := peerAddress(req.IPv6, 128, netip.MustParsePrefix("fd66:7064:616c:696e::/64"))
	if err != nil {
		return nil, nil, "", err
	}
	server, err := base64.StdEncoding.Strict().DecodeString(req.ServerPublicKey)
	if err != nil || len(server) != 32 || bytes.Equal(server, make([]byte, 32)) {
		return nil, nil, "", errors.New("invalid server public key")
	}
	dns := netip.MustParseAddr("10.66.0.1")
	tun, stack, err := netstack.CreateNetTUN([]netip.Addr{ipv4, ipv6}, []netip.Addr{dns}, 1400)
	if err != nil {
		return nil, nil, "", errors.New("could not create userspace tunnel")
	}
	tunnel := device.NewDevice(tun, conn.NewDefaultBind(), device.NewLogger(device.LogLevelSilent, ""))
	private := key.Bytes()
	defer clear(private)
	var settings bytes.Buffer
	defer func() { clear(settings.Bytes()) }()
	fmt.Fprintf(&settings, "private_key=%x\npublic_key=%x\nendpoint=%s\n", private, server, req.Endpoint)
	settings.WriteString("allowed_ip=0.0.0.0/0\nallowed_ip=::/0\npersistent_keepalive_interval=25\n")
	if err := tunnel.IpcSetOperation(bytes.NewReader(settings.Bytes())); err != nil {
		tunnel.Close()
		return nil, nil, "", errors.New("could not configure WireGuard")
	}
	if err := tunnel.Up(); err != nil {
		tunnel.Close()
		return nil, nil, "", errors.New("could not start WireGuard")
	}
	fp := sha256.Sum256(server)
	return tunnel, stack, hex.EncodeToString(fp[:]), nil
}

func peerStatus(tunnel *device.Device) map[string]any {
	status := map[string]any{"type": "status", "configured": tunnel != nil}
	if tunnel == nil {
		return status
	}
	uapi, err := tunnel.IpcGet()
	if err != nil {
		return status
	}
	for line := range strings.SplitSeq(uapi, "\n") {
		key, value, _ := strings.Cut(line, "=")
		switch key {
		case "last_handshake_time_sec", "tx_bytes", "rx_bytes":
			if n, err := strconv.ParseUint(value, 10, 64); err == nil {
				status[key] = n
			}
		}
	}
	return status
}

func benchmarkClient(stack *netstack.Net, proxy, originIPv4 string) *http.Client {
	transport := &http.Transport{
		TLSHandshakeTimeout: 15 * time.Second,
		DisableKeepAlives:   true,
		DisableCompression:  true,
		TLSNextProto:        map[string]func(string, *tls.Conn) http.RoundTripper{},
	}
	if stack != nil {
		transport.DialContext = func(ctx context.Context, _, address string) (net.Conn, error) {
			if originIPv4 != "" {
				_, port, err := net.SplitHostPort(address)
				if err != nil {
					return nil, err
				}
				address = net.JoinHostPort(originIPv4, port)
			}
			return stack.DialContext(ctx, "tcp4", address)
		}
	}
	if proxy != "" {
		proxyURL, err := url.Parse(proxy)
		if err != nil {
			panic("invalid built-in Direct proxy address")
		}
		transport.Proxy = http.ProxyURL(proxyURL)
	}
	return &http.Client{
		Transport: transport,
		CheckRedirect: func(_ *http.Request, _ []*http.Request) error {
			return http.ErrUseLastResponse
		},
	}
}

func validBenchmark(req command) bool {
	if req.OriginIPv4 != "" {
		ip, err := netip.ParseAddr(req.OriginIPv4)
		if err != nil || !ip.Is4() || !ip.IsGlobalUnicast() || ip.IsPrivate() ||
			netip.MustParsePrefix("100.64.0.0/10").Contains(ip) || req.Path != "wireguard" {
			return false
		}
	}
	origin, err := url.Parse(req.URL)
	return err == nil && origin.Scheme == "https" && origin.Hostname() != "" &&
		origin.User == nil && origin.Fragment == "" &&
		req.Bytes > 0 && req.Bytes <= maxTestBytes &&
		(req.Path == "wireguard" || req.Path == "pac") &&
		(req.Workload == "download" || req.Workload == "parallel" || req.Workload == "upload")
}

type zeroBody struct{}

func (zeroBody) Read(buffer []byte) (int, error) {
	clear(buffer)
	return len(buffer), nil
}

func runStream(parent context.Context, client *http.Client, req command) (result streamResult) {
	begin := time.Now()
	defer func() { result.ElapsedSeconds = time.Since(begin).Seconds() }()
	ctx, cancel := context.WithTimeout(parent, transferTimeout)
	defer cancel()
	method := http.MethodGet
	var payload io.Reader
	written := make(chan error, 1)
	if req.Workload == "upload" {
		method = http.MethodPost
		payload = io.LimitReader(zeroBody{}, req.Bytes)
		ctx = httptrace.WithClientTrace(ctx, &httptrace.ClientTrace{
			WroteRequest: func(info httptrace.WroteRequestInfo) {
				select {
				case written <- info.Err:
				default:
				}
			},
		})
	}
	request, err := http.NewRequestWithContext(ctx, method, req.URL, payload)
	if err != nil {
		result.Error = "invalid request"
		return
	}
	if method == http.MethodPost {
		request.ContentLength = req.Bytes
		request.Header.Set("Content-Type", "application/octet-stream")
	} else {
		request.Header.Set("Range", fmt.Sprintf("bytes=0-%d", req.Bytes-1))
	}
	reply, err := client.Do(request)
	if err != nil {
		result.Error = "HTTP transport failed"
		if errors.Is(err, context.DeadlineExceeded) {
			result.Error = "HTTP transport timed out"
		} else if errors.Is(err, context.Canceled) {
			result.Error = "HTTP transfer canceled"
		}
		return
	}
	defer reply.Body.Close()
	result.HTTPStatus = reply.StatusCode
	if method == http.MethodPost {
		if reply.StatusCode < 200 || reply.StatusCode >= 300 {
			result.Error = "upload rejected by origin"
			return
		}
		body, err := io.ReadAll(io.LimitReader(reply.Body, 64*1024))
		if err != nil {
			result.Error = "upload response incomplete"
			return
		}
		select {
		case err := <-written:
			if err != nil {
				result.Error = "upload incomplete"
				return
			}
		case <-ctx.Done():
			result.Error = "upload timed out"
			return
		}
		received := reply.Header.Get("X-Bytes-Received")
		if size, found := strings.CutPrefix(strings.TrimSpace(string(body)), "size="); found {
			received = size
		}
		if received != "" && received != strconv.FormatInt(req.Bytes, 10) {
			result.Error = "origin reported incomplete upload"
			return
		}
		result.Bytes = req.Bytes
		return
	}
	expectedRange := fmt.Sprintf("bytes 0-%d/", req.Bytes-1)
	if reply.StatusCode != http.StatusPartialContent ||
		!strings.HasPrefix(reply.Header.Get("Content-Range"), expectedRange) {
		result.Error = "origin did not honor range"
		return
	}
	result.Bytes, err = io.Copy(io.Discard, io.LimitReader(reply.Body, req.Bytes+1))
	if err != nil || result.Bytes != req.Bytes {
		result.Error = "download size mismatch"
	}
	return
}

func benchmark(ctx context.Context, out *json.Encoder, client *http.Client, req command) {
	streams := 1
	if req.Workload == "parallel" {
		streams = 4
	}
	results := make([]streamResult, streams)
	start := make(chan struct{})
	var group sync.WaitGroup
	group.Add(streams)
	for i := range results {
		go func() {
			defer group.Done()
			<-start
			results[i] = runStream(ctx, client, req)
		}()
	}
	_ = out.Encode(map[string]any{
		"type": "benchmark_start", "path": req.Path, "workload": req.Workload,
		"streams": streams, "bytes_per_stream": req.Bytes, "at": time.Now(),
	})
	begin := time.Now()
	close(start)
	group.Wait()
	elapsed := time.Since(begin).Seconds()
	var transferred int64
	success := 0
	for _, result := range results {
		transferred += result.Bytes
		if result.Error == "" {
			success++
		}
	}
	_ = out.Encode(map[string]any{
		"type": "benchmark_result", "path": req.Path, "workload": req.Workload,
		"streams": streams, "success": success, "bytes": transferred,
		"elapsed_seconds": elapsed, "mbps": float64(transferred) * 8e-6 / elapsed,
		"per_stream": results, "at": time.Now(),
	})
}

func run(parent context.Context, in io.Reader, output io.Writer, proxy string, idleTimeout time.Duration) error {
	key, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		return errors.New("could not generate client key")
	}
	out := json.NewEncoder(output)
	if err := out.Encode(map[string]string{
		"type": "public_key", "public_key": base64.StdEncoding.EncodeToString(key.PublicKey().Bytes()),
	}); err != nil {
		return errors.New("could not send public key to controller")
	}
	ctx, cancel := context.WithCancel(parent)
	defer cancel()
	idle := time.NewTimer(idleTimeout)
	defer idle.Stop()
	lines := make(chan []byte)
	inputError := make(chan error, 1)
	go func() {
		defer close(lines)
		defer cancel()
		scanner := bufio.NewScanner(in)
		scanner.Buffer(make([]byte, 4096), 16*1024)
		for scanner.Scan() {
			select {
			case lines <- bytes.Clone(scanner.Bytes()):
			case <-ctx.Done():
				return
			}
		}
		inputError <- scanner.Err()
	}()
	var tunnel *device.Device
	var stack *netstack.Net
	defer func() {
		if tunnel != nil {
			tunnel.Close()
		}
	}()
	for {
		var line []byte
		var open bool
		select {
		case <-parent.Done():
			return nil
		case <-idle.C:
			return nil
		case line, open = <-lines:
			if !open {
				if err := <-inputError; err != nil {
					return errors.New("could not read control message")
				}
				return nil
			}
		}
		sendError := func(message string) {
			_ = out.Encode(map[string]string{"type": "error", "error": message})
		}
		var req command
		if err := json.Unmarshal(line, &req); err != nil {
			sendError("invalid control message")
			continue
		}
		idle.Reset(idleTimeout)
		switch req.Action {
		case "configure":
			if tunnel != nil {
				sendError("already configured")
				continue
			}
			var fp string
			tunnel, stack, fp, err = configure(key, req)
			if err != nil {
				sendError(err.Error())
				continue
			}
			key = nil
			_ = out.Encode(map[string]string{"type": "ready", "server_fingerprint": fp})
		case "benchmark":
			if !validBenchmark(req) {
				sendError("invalid benchmark options")
				continue
			}
			if req.Path == "pac" {
				benchmark(ctx, out, benchmarkClient(nil, proxy, ""), req)
			} else if stack != nil {
				benchmark(ctx, out, benchmarkClient(stack, "", req.OriginIPv4), req)
			} else {
				sendError("WireGuard is not configured")
			}
		case "status":
			_ = out.Encode(peerStatus(tunnel))
		case "close":
			return out.Encode(map[string]string{"type": "closed"})
		default:
			sendError("unknown action")
		}
	}
}

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM, syscall.SIGHUP)
	defer stop()
	if err := run(ctx, os.Stdin, os.Stdout, pacProxy, controlIdleTimeout); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
