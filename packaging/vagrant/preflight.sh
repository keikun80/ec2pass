#!/usr/bin/env bash
# Host-side checks shared by the Vagrant runners, run before `vagrant up`.
# Source this file, then call: vagrant_preflight <machine-name> <min-free-GB>
#
# 1. VirtualBox registrations whose .vbox file is gone show up as "<inaccessible>".
#    Vagrant's VM-name collision check runs `showvminfo` on every registered VM and
#    aborts with E_ACCESSDENIED on such an entry, even one from another project.
#    They are listed and the run stops; CLEAN_STALE_VMS=1 unregisters them instead.
# 2. A .vagrant/machines/<name>/virtualbox/id pointing at a VM VirtualBox no longer
#    knows makes every vagrant command fail; that id file is removed so the VM is
#    created again.
# 3. Box import, guest builds and nested guest images grow the host disk by many GB;
#    a run that fills the disk leaves VirtualBox in a broken state, so stop early.

vagrant_virtualbox_xml() {
    local f
    for f in "$HOME/Library/VirtualBox/VirtualBox.xml" "$HOME/.config/VirtualBox/VirtualBox.xml" "$HOME/.VirtualBox/VirtualBox.xml"; do
        if [ -f "$f" ]; then
            echo "$f"
            return
        fi
    done
}

vagrant_preflight_stale_registrations() {
    local xml uuid src blocked=0
    xml="$(vagrant_virtualbox_xml)"
    while read -r uuid; do
        [ -n "$uuid" ] || continue
        src=""
        if [ -n "$xml" ]; then
            src="$(grep -o "<MachineEntry uuid=\"{$uuid}\" src=\"[^\"]*\"" "$xml" | sed 's/.* src="\(.*\)"/\1/')"
        fi
        if [ -n "$src" ] && [ -e "$src" ]; then
            echo -e "${RED}VirtualBox VM {$uuid} is inaccessible but its file still exists: $src${NC}" >&2
            echo -e "  Fix its permissions or state in VirtualBox, then run again." >&2
            blocked=1
        elif [ "${CLEAN_STALE_VMS:-0}" = "1" ]; then
            VBoxManage unregistervm "$uuid" >/dev/null
            echo -e "  ${GREEN}Unregistered stale VirtualBox entry {$uuid} (${src:-file path unknown})${NC}"
        else
            echo -e "${RED}Stale VirtualBox registration {$uuid}: ${src:-file path unknown} no longer exists.${NC}" >&2
            echo -e "  Vagrant fails on it with E_ACCESSDENIED. Remove it with:" >&2
            echo -e "    VBoxManage unregistervm $uuid" >&2
            echo -e "  or re-run with CLEAN_STALE_VMS=1 to unregister every stale entry." >&2
            blocked=1
        fi
    done < <(VBoxManage list vms | sed -n 's/^"<inaccessible>" {\(.*\)}$/\1/p')
    return "$blocked"
}

vagrant_preflight_stale_id() {
    local machine="$1" id_file id
    id_file="${PROJECT_ROOT}/.vagrant/machines/${machine}/virtualbox/id"
    [ -f "$id_file" ] || return 0
    id="$(tr -d '[:space:]' <"$id_file")"
    if ! VBoxManage list vms | grep -q "{$id}"; then
        rm -f "$id_file"
        echo -e "  ${YELLOW}Removed stale Vagrant id for '${machine}' (VM {$id} is gone); it will be recreated.${NC}"
    fi
}

vagrant_preflight_disk() {
    local min_gb="$1" avail_gb
    avail_gb=$(( $(df -Pk "$PROJECT_ROOT" | awk 'NR==2 {print $4}') / 1024 / 1024 ))
    echo -e "Host free disk space: ${CYAN}${avail_gb} GB${NC} (need ${min_gb} GB)"
    if [ "$avail_gb" -lt "$min_gb" ] && [ "${SKIP_DISK_CHECK:-0}" != "1" ]; then
        echo -e "${RED}Error: not enough free disk space for this run.${NC}" >&2
        echo -e "  Space to reclaim: old images in the ec2pass image cache, unused boxes ('vagrant box prune')," >&2
        echo -e "  destroyed-but-registered VMs. Set SKIP_DISK_CHECK=1 to run anyway." >&2
        return 1
    fi
}

vagrant_preflight() {
    local machine="$1" min_gb="$2"
    if ! command -v VBoxManage >/dev/null 2>&1; then
        echo -e "${RED}Error: VirtualBox VBoxManage not found in PATH.${NC}" >&2
        return 1
    fi
    vagrant_preflight_disk "$min_gb" || return 1
    vagrant_preflight_stale_registrations || return 1
    vagrant_preflight_stale_id "$machine"
}
