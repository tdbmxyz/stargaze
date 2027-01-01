{config, lib, pkgs, ...}: {
  options.services.stargaze.joycon2.enable =
    lib.mkEnableOption "Stargaze Joy-Con 2 BLE helper and charging grip access";

  config = lib.mkIf config.services.stargaze.joycon2.enable {
    hardware.bluetooth.enable = true;
    environment.systemPackages = [(import ./joycon2.nix {inherit pkgs;})];
    # SDL opens the vendor-specific configuration interface with libusb.
    services.udev.extraRules = ''
      SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ATTR{idVendor}=="057e", ATTR{idProduct}=="2066|2067|2069", TAG+="uaccess"
      SUBSYSTEM=="hidraw", ATTRS{idVendor}=="057e", ATTRS{idProduct}=="2066|2067|2069", TAG+="uaccess"
    '';
  };
}
