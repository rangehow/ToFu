"""Compile trusted native application defaults through existing policy owners."""
from lib.agent_core.native_content_contract import MODEL_COUNTER_SCHEMA, TERMINAL_PERSISTENCE_SCHEMA
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tasks_pkg.native_http_policy import compile_native_http_policy
from lib.tasks_pkg.native_resources import compile_native_resources


def compile_native_application_profile(*, transport, launch_policy, http_overrides=None):
    """Return detached production defaults for explicit application composition."""
    profile = compile_native_resources({}, transport=transport, launch_policy=launch_policy)
    counter_rules = MODEL_COUNTER_SCHEMA['properties']
    return _bridge.call('lifecycle_and_delivery.native_compile_application_profile', {
        'profile': profile,
        'http_policy': compile_native_http_policy(http_overrides),
        'counter_depth': counter_rules['depth']['default'],
        'counter_stack_bytes': counter_rules['worker_stack_bytes']['default'],
        'persistence_attempts': TERMINAL_PERSISTENCE_SCHEMA['properties']['attempts']['default'],
        'frame_maximum': launch_policy['frame_maximum'],
        'transport_frame_bytes': transport.frame_bytes,
    }, sanitize=True)


def compose_native_application(*, archive, sha256, working_directory, launch_policy,
                               shutdown_seconds, configuration=None, **root_options):
    """Return existing create_production_app arguments for a trusted release."""
    from lib.agent_core.native_image import NativeArchiveImage
    from lib.tasks_pkg.native_application import NativeRootConfiguration
    from lib.tasks_pkg.native_resources import compile_native_transport_budget
    from lib.version import __version__

    budget = compile_native_transport_budget(launch_policy=launch_policy, shutdown_seconds=shutdown_seconds)
    profile = (compile_native_application_profile(transport=budget, launch_policy=launch_policy)
               if configuration is None else configuration)
    root = NativeRootConfiguration(configuration=profile, working_directory=working_directory, **root_options)
    image = NativeArchiveImage(archive=archive, sha256=sha256, application_version=__version__, budget=budget)
    return {'native_image': image, 'native_root': root}
