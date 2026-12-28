module Ticket exposing (Status(..), Ticket, all, fromString, isClosed, isLive, label)


type Status
    = Open
    | InProgress
    | Closed


type alias Ticket =
    { title : String, status : Status }


{-| What a status is called
-}
label : Status -> String
label status =
    case status of
        Open ->
            "Open"

        InProgress ->
            "In progress"

        Closed ->
            "Closed"


all : List Status
all =
    [ Open, InProgress, Closed ]


fromString : String -> Maybe Status
fromString text =
    case text of
        "open" ->
            Just Open

        "in-progress" ->
            Just InProgress

        "closed" ->
            Just Closed

        _ ->
            Nothing


isClosed : Status -> Bool
isClosed status =
    case status of
        Closed ->
            True

        _ ->
            False


isLive : Ticket -> Bool
isLive ticket =
    ticket.status == Open || ticket.status == InProgress
