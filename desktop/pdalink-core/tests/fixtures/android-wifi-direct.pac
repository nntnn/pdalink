function FindProxyForURL(url, host) {
  host = host.toLowerCase().replace(/\.$/, '').replace(/^\[|\]$/g, '');
  if (host == "192.168.49.1"
      || (host.indexOf('.') < 0 && host.indexOf(':') < 0)
      || /\.(localhost|local|lan|home\.arpa)$/.test(host) || host == 'home.arpa') {
    return 'DIRECT';
  }
  if (/^(\d{1,3}\.){3}\d{1,3}$/.test(host)
      && /^(10\.|127\.|169\.254\.|172\.(1[6-9]|2[0-9]|3[01])\.|192\.168\.)/.test(host)) {
    return 'DIRECT';
  }
  if (/^(f[cd][0-9a-f]{2}|fe[89ab][0-9a-f]):/.test(host)
      || /^(0*:)*:0*1$|^(0*:){7}0*1$/.test(host)) {
    return 'DIRECT';
  }
  return "PROXY 192.168.49.1:8001";
}
