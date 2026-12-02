use windows::Win32::Networking::NetworkListManager::{
    INetworkListManager, NetworkListManager, NLM_CONNECTIVITY_IPV4_INTERNET,
    NLM_CONNECTIVITY_IPV6_INTERNET,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};

pub fn check_currently_online() -> bool {
    unsafe {
        // OK if thread already initialized with STA (RPC_E_CHANGED_MODE)
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let nlm: windows::core::Result<INetworkListManager> =
            CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL);
        let Ok(manager) = nlm else {
            return true;
        };
        let Ok(conn) = manager.GetConnectivity() else {
            return true;
        };
        let internet_mask =
            NLM_CONNECTIVITY_IPV4_INTERNET.0 | NLM_CONNECTIVITY_IPV6_INTERNET.0;
        (conn.0 & internet_mask) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connectivity_query_does_not_panic() {
        let _ = check_currently_online();
    }
}
