pub mod league;
pub mod player;
pub mod tournament;
pub mod tournament_details;
pub mod tournament_entry;
pub mod tournament_organizer;

/// The six CRUD models, as an entity set. The CRUD setup creates their tables:
/// never migrate them.
#[cfg_attr(not(feature = "migrations"), allow(dead_code))]
pub const ENTITIES: canyon_sql::Entities = canyon_sql::entities![
    league::League,
    player::Player,
    tournament::Tournament,
    tournament_details::TournamentDetails,
    tournament_entry::TournamentEntry,
    tournament_organizer::TournamentOrganizer,
];
