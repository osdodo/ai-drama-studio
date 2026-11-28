-- ComfyUI workflows and the demo (Mock) are no longer offered: delete those accounts (workflow files and keychain / key file entries are left alone).
DELETE FROM accounts WHERE protocol IN ('comfyui', 'mock');
