pub struct Server;
impl Server {
    pub fn start(_host: &std::rc::Rc<crate::host::Host>) -> anyhow::Result<Self> {
        Ok(Self)
    }
    pub fn stop(self) {}
}
impl crate::host::Host {
    pub(crate) async fn answer_cli_request(
        self: &std::rc::Rc<Self>,
        _c: &jsrt::Value,
        _s: &crate::db::sessions::Session,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    pub(crate) async fn run_approved_command(
        self: &std::rc::Rc<Self>,
        _s: &crate::db::sessions::Session,
        _p: jsrt::Value,
        _a: &crate::db::pending::PendingApproval,
        _u: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}
