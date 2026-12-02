"""Evidence-backed model profiles and conservative role selection (pure-Rust backed)."""

from lib.log import get_logger
from lib.model_profiles._catalog import configured_model_profiles
from lib.model_profiles._profile import build_model_profile, infer_model_family
from lib.model_profiles._selection import select_model_for_tier

logger = get_logger(__name__)
__all__ = ['build_model_profile', 'configured_model_profiles', 'infer_model_family', 'select_model_for_tier']
