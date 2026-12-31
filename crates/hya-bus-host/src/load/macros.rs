/// Trait methods that return a boxed future.
#[macro_export]
macro_rules! box_async {
    ($self:ident; $($name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $name<'a>(&'a $self, $($arg: $ty),*) -> BoxFuture<'a, $ret> { Box::pin(async move { $($body)* }) })*
    };
    (mut $self:ident; $($name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $name<'a>(&'a mut $self, $($arg: $ty),*) -> BoxFuture<'a, $ret> { Box::pin(async move { $($body)* }) })*
    };
}

/// Handler methods for calls from a native bundle.
#[macro_export]
macro_rules! rpc_handler {
    ($self:ident; $($name:ident ( $in_pat:ident : $req:ty ) -> $res:ty { $($body:tt)* })*) => {
        $(async fn $name(&$self, _: &Incoming, $in_pat: Packet<$req, Attachment>) -> Result<Packet<$res, Attachment>, CallError> { $($body)* })*
    };
}

macro_rules! offer_dispatch {
    ($rpc:expr, $iface:expr, $mod:ident, $handler:expr) => {{
        let h = Arc::new($handler);
        offer_host_rpc($rpc, $iface, $mod::ID, true, move |call, pkt| {
            let h = Arc::clone(&h);
            async move {
                let o = call.options;
                Reply::from(
                    $mod::dispatch(&*h, &call, $mod::REVISION, o.method_id, o.encoding, pkt).await,
                )
            }
        })
    }};
}
