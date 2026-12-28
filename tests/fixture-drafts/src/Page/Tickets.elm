module Page.Tickets exposing (view)

import Html exposing (Html, div, text)
import Html.Attributes as Attr
import Ticket exposing (Status(..), Ticket)


view : List Ticket -> Html msg
view tickets =
    div []
        [ div [] [ column Open tickets, column Closed tickets ]
        , div [] (List.map badge tickets)
        ]


column : Status -> List Ticket -> Html msg
column status tickets =
    div [] (List.map (\ticket -> text ticket.title) (List.filter (\ticket -> ticket.status == status) tickets))


badge : Ticket -> Html msg
badge ticket =
    let
        ( color, isBold ) =
            case ( ticket.status, ticket.title ) of
                ( Open, "" ) ->
                    ( "red", True )

                ( Open, _ ) ->
                    ( "green", True )

                ( InProgress, _ ) ->
                    ( "orange", False )

                ( Closed, _ ) ->
                    ( "grey", False )
    in
    div [ Attr.style "color" color, Attr.classList [ ( "bold", isBold ), ( "new", ticket.status == Open ) ] ]
        [ text (Ticket.label ticket.status) ]
