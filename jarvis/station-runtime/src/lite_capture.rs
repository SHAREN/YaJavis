//! Read-only capture state for the tested Station Lite 1 firmware.

const STATUS: [&str; 2] = [
    "/proc/asound/card0/pcm0c/sub0/status",
    "/proc/asound/card0/pcm1c/sub0/status",
];

fn running_owner(status: &str) -> Option<u32> {
    let mut lines = status.lines();
    if lines.next()?.strip_prefix("state:")?.trim() != "RUNNING" {
        return None;
    }
    let pid = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim() == "owner_pid").then_some(value.trim())
    })?.parse::<u32>().ok()?;
    (pid > 0).then_some(pid)
}

fn shared_owner(loopback: &str, microphones: &str) -> Option<u32> {
    let loopback = running_owner(loopback)?;
    let microphones = running_owner(microphones)?;
    (loopback == microphones).then_some(microphones)
}

pub fn owner() -> Option<u32> {
    shared_owner(&std::fs::read_to_string(STATUS[0]).ok()?, &std::fs::read_to_string(STATUS[1]).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_streams_must_be_running_under_the_same_owner() {
        const RUNNING: &str = "state: RUNNING\nowner_pid   : 1918\ndelay: 160\n";
        assert_eq!(shared_owner(RUNNING, RUNNING), Some(1918));
        for invalid in ["closed\n", "state: XRUN\nowner_pid: 1918\n", "state: RUNNING\n", "state: RUNNING\nowner_pid: 1900\n"] {
            assert_eq!(shared_owner(RUNNING, invalid), None);
            assert_eq!(shared_owner(invalid, RUNNING), None);
        }
    }
}
