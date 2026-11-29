//! A tenant's own Go, Java, Ruby, Perl, .NET and Erlang applications for real: each is built by
//! its install step as the tenant's user (read-only root, no capabilities) and answers HTTP by
//! name on the tenant's network.
//!
//! The SDK images are large, so this runs only for the kinds named in
//! `BUILTPANEL_TEST_RUNTIMES` (for example `go java`); without it the test does nothing. Needs
//! rootless Docker and the network.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::{
    os::unix::fs::PermissionsExt as _, path::Path, path::PathBuf, sync::Arc, time::Duration,
};

use builtpanel_docker_manager::{ContainerSpec, DockerManager, Name, Network};
use builtpanel_domain::TenantUsername;
use builtpanel_node_agent::ops::{
    runtimeapp::{remove_runtime_app, set_runtime_app},
    tenant::TenantContext,
};
use builtpanel_node_protocol::{Operation, Output};
use builtpanel_tenant_stack::{Allowlist, Role, files_volume_name, network_name};
use uuid::Uuid;

fn docker_socket() -> PathBuf {
    if let Some(path) = std::env::var_os("BUILTPANEL_TEST_DOCKER_SOCKET") {
        return PathBuf::from(path);
    }
    let uid = std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find(|l| l.starts_with("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1).map(str::to_owned))
        .unwrap();
    PathBuf::from(format!("/run/user/{uid}/docker.sock"))
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = dir.join(name);
        let parent = path.parent().unwrap();
        std::fs::create_dir_all(parent).unwrap();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::write(&path, text).unwrap();
    }
}

/// A small web application of each kind that answers `<kind>:<port>`, and its start command.
fn project(kind: &str) -> (Vec<(&'static str, &'static str)>, Vec<&'static str>) {
    match kind {
        "go" => (
            vec![
                ("go.mod", "module hello\n\ngo 1.26\n"),
                (
                    "main.go",
                    "package main\n\nimport (\n\t\"fmt\"\n\t\"net/http\"\n\t\"os\"\n)\n\n\
                     func main() {\n\tport := os.Getenv(\"PORT\")\n\
                     \thttp.HandleFunc(\"/\", func(w http.ResponseWriter, r *http.Request) { fmt.Fprint(w, \"go:\"+port) })\n\
                     \thttp.ListenAndServe(\"0.0.0.0:\"+port, nil)\n}\n",
                ),
            ],
            vec!["./bin/hello"],
        ),
        "java" => (
            vec![
                (
                    "pom.xml",
                    "<project xmlns=\"http://maven.apache.org/POM/4.0.0\">\n\
                     <modelVersion>4.0.0</modelVersion><groupId>t</groupId><artifactId>hello</artifactId>\
                     <version>1.0</version><packaging>jar</packaging>\n\
                     <properties><maven.compiler.release>21</maven.compiler.release>\
                     <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding></properties>\n\
                     <build><plugins><plugin><groupId>org.apache.maven.plugins</groupId>\
                     <artifactId>maven-jar-plugin</artifactId><configuration><archive><manifest>\
                     <mainClass>Hello</mainClass></manifest></archive></configuration></plugin>\
                     </plugins></build></project>\n",
                ),
                (
                    "src/main/java/Hello.java",
                    "import com.sun.net.httpserver.HttpServer;\nimport java.net.InetSocketAddress;\n\
                     public class Hello { public static void main(String[] a) throws Exception {\n\
                     int port = Integer.parseInt(System.getenv(\"PORT\"));\n\
                     HttpServer s = HttpServer.create(new InetSocketAddress(\"0.0.0.0\", port), 0);\n\
                     s.createContext(\"/\", x -> { byte[] b = (\"java:\" + port).getBytes();\n\
                     x.sendResponseHeaders(200, b.length); x.getResponseBody().write(b); x.close(); });\n\
                     s.start(); } }\n",
                ),
            ],
            vec!["java", "-jar", "target/hello-1.0.jar"],
        ),
        "ruby" => (
            vec![
                ("Gemfile", "source \"https://rubygems.org\"\n"),
                (
                    "app.rb",
                    "require 'socket'\nport = ENV.fetch('PORT')\nserver = TCPServer.new('0.0.0.0', port.to_i)\n\
                     loop do\n  c = server.accept\n  while (l = c.gets) && l != \"\\r\\n\"; end\n\
                     body = \"ruby:#{port}\"\n  c.write(\"HTTP/1.1 200 OK\\r\\nContent-Length: #{body.bytesize}\\r\\nConnection: close\\r\\n\\r\\n#{body}\")\n\
                     c.close\nend\n",
                ),
            ],
            vec!["bundle", "exec", "ruby", "app.rb"],
        ),
        "perl" => (
            vec![
                ("cpanfile", "requires 'HTTP::Tiny';\n"),
                (
                    "app.pl",
                    "use strict; use IO::Socket::INET;\nmy $port = $ENV{PORT};\n\
                     my $s = IO::Socket::INET->new(LocalAddr => '0.0.0.0', LocalPort => $port, Listen => 5, ReuseAddr => 1) or die $!;\n\
                     while (my $c = $s->accept) { while (my $l = <$c>) { last if $l eq \"\\r\\n\" }\n\
                     my $b = \"perl:$port\"; print $c \"HTTP/1.1 200 OK\\r\\nContent-Length: \" . length($b) . \"\\r\\nConnection: close\\r\\n\\r\\n$b\"; close $c }\n",
                ),
            ],
            vec!["perl", "app.pl"],
        ),
        "dotnet" => (
            vec![
                (
                    "hello.csproj",
                    "<Project Sdk=\"Microsoft.NET.Sdk.Web\"><PropertyGroup>\
                     <TargetFramework>net11.0</TargetFramework><ImplicitUsings>enable</ImplicitUsings>\
                     </PropertyGroup></Project>\n",
                ),
                (
                    "Program.cs",
                    "var app = WebApplication.Create(args);\n\
                     app.MapGet(\"/\", () => \"dotnet:\" + Environment.GetEnvironmentVariable(\"PORT\"));\n\
                     app.Run();\n",
                ),
            ],
            vec!["dotnet", "out/hello.dll"],
        ),
        "erlang" => (
            vec![
                (
                    "rebar.config",
                    "{erl_opts, []}.\n{deps, []}.\n\
                     {relx, [{release, {hello, \"0.1.0\"}, [hello]}, {mode, prod}, {extended_start_script, true}]}.\n",
                ),
                (
                    "src/hello.app.src",
                    "{application, hello, [{vsn, \"0.1.0\"}, {registered, []}, {mod, {hello, []}},\n\
                     {applications, [kernel, stdlib]}, {env, []}]}.\n",
                ),
                (
                    "src/hello.erl",
                    "-module(hello).\n-behaviour(application).\n-export([start/2, stop/1, accept/2]).\n\
                     start(_, _) ->\n    Port = list_to_integer(os:getenv(\"PORT\")),\n\
                     {ok, L} = gen_tcp:listen(Port, [binary, {active, false}, {reuseaddr, true}, {packet, http_bin}]),\n\
                     Pid = spawn(fun() -> accept(L, Port) end),\n    ok = gen_tcp:controlling_process(L, Pid),\n\
                     {ok, spawn(fun() -> receive stop -> ok end end)}.\n\
                     stop(_) -> ok.\n\
                     accept(L, Port) ->\n    {ok, S} = gen_tcp:accept(L),\n    skip(S),\n\
                     B = \"erlang:\" ++ integer_to_list(Port),\n\
                     gen_tcp:send(S, [\"HTTP/1.1 200 OK\\r\\nContent-Length: \", integer_to_list(length(B)), \"\\r\\nConnection: close\\r\\n\\r\\n\", B]),\n\
                     gen_tcp:close(S),\n    accept(L, Port).\n\
                     skip(S) ->\n    case gen_tcp:recv(S, 0, 5000) of\n        {ok, http_eoh} -> ok;\n\
                     {ok, _} -> skip(S);\n        _ -> ok\n    end.\n",
                ),
            ],
            vec!["_build/prod/rel/hello/bin/hello", "foreground"],
        ),
        other => panic!("no project for {other}"),
    }
}

#[tokio::test]
#[ignore = "needs rootless Docker and the network"]
async fn every_new_runtime_builds_a_project_and_answers() {
    let kinds = std::env::var("BUILTPANEL_TEST_RUNTIMES").unwrap_or_default();
    let kinds: Vec<&str> = kinds.split_whitespace().collect();
    if kinds.is_empty() {
        eprintln!("BUILTPANEL_TEST_RUNTIMES is not set: nothing to check");
        return;
    }
    let base = std::env::temp_dir().join("bp-runtimes-build-live");
    let _ = std::fs::remove_dir_all(&base);
    let tenants = base.join("tenants");
    let state = base.join("state");
    std::fs::create_dir_all(state.join("vhosts")).unwrap();
    let tenant = Uuid::now_v7();
    let www = tenants.join(tenant.to_string()).join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::set_permissions(&www, std::fs::Permissions::from_mode(0o777)).unwrap();

    let username = TenantUsername::parse("bob").unwrap();
    let docker = DockerManager::connect(&docker_socket()).unwrap();
    let network = network_name(&username).unwrap();
    let files = files_volume_name(&username).unwrap();
    let _ = docker
        .remove(&Name::parse("bp-rtbprobe").unwrap(), true)
        .await;
    let _ = docker.remove_volume(&files).await;
    docker.ensure_network(&network, false).await.unwrap();
    docker
        .create_bind_volume(&files, &www, &tenants)
        .await
        .unwrap();
    let context = Arc::new(TenantContext {
        helper_socket: base.join("no-helper.sock"),
        tenants_root: tenants,
        docker: DockerManager::connect(&docker_socket()).unwrap(),
        vhosts_root: state.join("vhosts"),
    });
    let allowlist = Allowlist::embedded().unwrap();
    let probe_image = allowlist.runtime_image(Role::Node, "24").unwrap().clone();
    docker.pull_image(&probe_image).await.unwrap();

    for kind in kinds {
        let (sources, command) = project(kind);
        let dir = www.join(kind);
        write(&dir, &sources);
        let port = 4000;
        // The newest version of the kind.
        let role = match kind {
            "go" => Role::Go,
            "java" => Role::Java,
            "ruby" => Role::Ruby,
            "perl" => Role::Perl,
            "dotnet" => Role::Dotnet,
            _ => Role::Erlang,
        };
        let op = Operation::SetRuntimeApp {
            app_id: Uuid::now_v7(),
            tenant_id: tenant,
            username: "bob".into(),
            uid: 10_000,
            kind: kind.into(),
            version: allowlist.runtime_versions(role)[0].to_owned(),
            name: kind.into(),
            dir: kind.into(),
            command: command.iter().map(|w| (*w).to_owned()).collect(),
            install: true,
            port,
            memory_mb: 512,
            env: None,
            image: None,
            run: None,
        };
        let out = set_runtime_app(context.clone(), op)
            .await
            .unwrap_or_else(|e| panic!("{kind}: {e:?}"));
        let host = format!("bp-bob-app-{kind}:{port}");
        assert_eq!(out, Output::RuntimeAppSet { host: host.clone() });

        // Asked by name from another container of the account's network; a JVM or an Erlang
        // release may need a few seconds more.
        let mut said = String::new();
        for _ in 0..10 {
            let mut spec =
                ContainerSpec::new(Name::parse("bp-rtbprobe").unwrap(), probe_image.clone());
            spec.entrypoint = vec!["node".into(), "-e".into()];
            spec.command = vec![format!(
                "fetch('http://{host}/').then(r => r.text()).then(t => console.log('ANSWER=' + t)).catch(e => console.log('ERROR=' + e))"
            )];
            spec.network = Network::Named(network.clone());
            let _ = docker
                .remove(&Name::parse("bp-rtbprobe").unwrap(), true)
                .await;
            said = docker
                .run_to_end(&spec, Duration::from_secs(60))
                .await
                .unwrap()
                .output;
            if said.contains("ANSWER=") {
                break;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        assert!(
            said.contains(&format!("ANSWER={kind}:{port}")),
            "{kind}: {said}"
        );

        let out = remove_runtime_app(
            context.clone(),
            Operation::RemoveRuntimeApp {
                tenant_id: tenant,
                username: "bob".into(),
                name: kind.into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(out, Output::RuntimeAppRemoved { existed: true });
    }
    let _ = docker.remove_volume(&files).await;
}
